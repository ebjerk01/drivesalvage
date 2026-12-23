// SPDX-License-Identifier: GPL-3.0-or-later
//! VMware VMDK, read only: hosted sparse extents (`monolithicSparse`,
//! `twoGbMaxExtentSparse`, `streamOptimized`), flat extents, and the text
//! descriptor that ties extents together; differencing disks through
//! `parentFileNameHint`.
//!
//! Layout:
//! - a sparse extent starts with a 512-byte header (little-endian): `KDMV`,
//!   version, flags (bit 0 valid newline test, bit 1 redundant grain table,
//!   bit 2 zeroed-grain entries, bit 16 compressed grains, bit 17 markers),
//!   capacity and grain size in sectors, the embedded descriptor (offset and
//!   size in sectors), grain table entries per table, the redundant and primary
//!   grain directory offsets, the overhead, the unclean-shutdown byte, the
//!   newline test characters and the compression algorithm (1 = deflate);
//! - the grain directory lists the sector of each grain table; a grain table
//!   entry gives the sector of a grain (0: not allocated, read from the parent
//!   or as zeros; 1: a zeroed grain);
//! - `streamOptimized`: the directory offset in the header is `GD_AT_END`, and the
//!   real header is the footer copy 1024 bytes before the end; each grain is a
//!   12-byte marker (logical sector, compressed size) and RFC 1950 (zlib) data;
//! - the descriptor (embedded, or a text `.vmdk` beside the extent files) holds
//!   `createType`, `parentFileNameHint` and extent lines
//!   `RW|RDONLY|NOACCESS <sectors> FLAT|SPARSE|ZERO|VMFS "file" [offset]`.
//!
//! ESXi `vmfsSparse` (COWD) and `seSparse` extents and raw device mappings are
//! refused with a message.
//!
//! Provenance: VMware Technical Note "Virtual Disk Format 1.1" (VMware, public
//! specification of the descriptor, hosted sparse extents, grain directories and
//! tables, and the stream-optimized format with markers); RFC 1950/1951 via the
//! `flate2` crate. Documentation only; original code; validated against
//! `qemu-img` (black box).

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::container::{
    bad, le16, le32, le64, pread, pread_lax, pread_vec, resolve_parent, Backing, ContainerInfo,
    ContainerKind, Decoder, MAX_CHUNK, MAX_TABLE,
};

/// Sparse extent magic.
pub const MAGIC: &[u8; 4] = b"KDMV";
/// ESX COW sparse magic (refused).
pub const COWD: &[u8; 4] = b"COWD";
const GD_AT_END: u64 = u64::MAX;
const SECTOR: u64 = 512;
/// Largest text descriptor read.
const MAX_DESCRIPTOR: u64 = 1 << 20;
/// Most extents accepted.
const MAX_EXTENTS: usize = 4096;

/// Whether the first bytes of a file are a VMDK (sparse extent, COWD or text
/// descriptor).
pub fn is_vmdk(head: &[u8]) -> bool {
    if head.starts_with(MAGIC) || head.starts_with(COWD) {
        return true;
    }
    let t = String::from_utf8_lossy(&head[..head.len().min(512)]);
    t.trim_start().starts_with("# Disk DescriptorFile")
}

fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}

struct Sparse {
    f: File,
    len: u64,
    grain: u64,
    gtes: u64,
    gd: Vec<u32>,
    compressed: bool,
    gt_cache: Vec<(u32, Vec<u32>)>,
    grain_cache: Option<(u64, Vec<u8>)>,
}

enum Kind {
    Flat { f: File, offset: u64 },
    Sparse(Box<Sparse>),
    Zero,
}

struct Extent {
    start: u64,
    sectors: u64,
    kind: Kind,
}

/// An opened VMDK.
pub struct Vmdk {
    extents: Vec<Extent>,
    size: u64,
    parent: Option<Backing>,
    variant: String,
    fields: Vec<(String, String)>,
    parents: Vec<String>,
    notes: Vec<String>,
}

/// The sparse header fields we use.
struct Header {
    flags: u32,
    capacity: u64,
    grain: u64,
    desc_off: u64,
    desc_size: u64,
    gtes: u64,
    rgd: u64,
    gd: u64,
    compress: u16,
}

fn header(b: &[u8]) -> Option<Header> {
    if b.len() < 79 || &b[..4] != MAGIC {
        return None;
    }
    Some(Header {
        flags: le32(b, 8),
        capacity: le64(b, 12),
        grain: le64(b, 20),
        desc_off: le64(b, 28),
        desc_size: le64(b, 36),
        gtes: u64::from(le32(b, 44)),
        rgd: le64(b, 48),
        gd: le64(b, 56),
        compress: le16(b, 77),
    })
}

/// One extent line of a descriptor.
struct ExtentLine {
    access: String,
    sectors: u64,
    kind: String,
    file: Option<String>,
    offset: u64,
}

struct Descriptor {
    create_type: String,
    parent_hint: Option<String>,
    extents: Vec<ExtentLine>,
    fields: Vec<(String, String)>,
}

fn parse_descriptor(text: &str) -> io::Result<Descriptor> {
    let mut d = Descriptor {
        create_type: String::new(),
        parent_hint: None,
        extents: Vec::new(),
        fields: Vec::new(),
    };
    for line in text.lines() {
        let l = line.trim().trim_end_matches('\0');
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').to_string();
            match k {
                "createType" => d.create_type = v,
                "parentFileNameHint" => d.parent_hint = Some(v),
                "CID" | "parentCID" | "ddb.adapterType" | "ddb.virtualHWVersion" => {
                    d.fields.push((k.to_string(), v))
                }
                _ => {}
            }
            continue;
        }
        let mut words = Vec::new();
        let mut rest = l;
        while !rest.is_empty() {
            rest = rest.trim_start();
            if let Some(r) = rest.strip_prefix('"') {
                let end = r.find('"').unwrap_or(r.len());
                words.push(r[..end].to_string());
                rest = r.get(end + 1..).unwrap_or("");
            } else {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                words.push(rest[..end].to_string());
                rest = &rest[end..];
            }
        }
        let access = words.first().map(String::as_str).unwrap_or("");
        if !matches!(access, "RW" | "RDONLY" | "NOACCESS") || words.len() < 3 {
            continue;
        }
        let sectors = words[1]
            .parse::<u64>()
            .map_err(|_| bad(format!("extent line '{l}': bad sector count")))?;
        if d.extents.len() >= MAX_EXTENTS {
            return Err(bad("too many extents in the descriptor"));
        }
        d.extents.push(ExtentLine {
            access: access.to_string(),
            sectors,
            kind: words[2].to_ascii_uppercase(),
            file: words.get(3).cloned(),
            offset: words.get(4).and_then(|o| o.parse().ok()).unwrap_or(0),
        });
    }
    Ok(d)
}

impl Sparse {
    fn open(f: File, len: u64, name: &str) -> io::Result<(Sparse, Header)> {
        let mut b = [0u8; 512];
        pread_lax(&f, 0, &mut b)?;
        let mut h = header(&b).ok_or_else(|| bad(format!("{name}: no KDMV header")))?;
        if h.gd == GD_AT_END {
            if len < 1536 {
                return Err(bad(format!("{name}: stream-optimized without a footer")));
            }
            pread(&f, len - 1024, &mut b)?;
            let foot = header(&b).ok_or_else(|| {
                bad(format!(
                    "{name}: no footer header 1024 bytes before the end"
                ))
            })?;
            h.gd = foot.gd;
            h.rgd = foot.rgd;
            if foot.gd == GD_AT_END {
                return Err(bad(format!("{name}: the footer has no grain directory")));
            }
        }
        if !h.grain.is_power_of_two() || h.grain < 8 || h.grain > 1 << 16 {
            return Err(bad(format!("{name}: grain size {} sectors", h.grain)));
        }
        if h.gtes == 0 || h.gtes > 1 << 16 {
            return Err(bad(format!(
                "{name}: {} grain table entries per table",
                h.gtes
            )));
        }
        if h.capacity > (1u64 << 52) {
            return Err(bad(format!("{name}: capacity {} sectors", h.capacity)));
        }
        let compressed = h.flags & (1 << 16) != 0;
        if compressed && h.compress != 1 {
            return Err(unsupported(format!(
                "{name}: compression algorithm {}",
                h.compress
            )));
        }
        let entries = h.capacity.div_ceil(h.grain).div_ceil(h.gtes);
        let read_gd = |off: u64| -> io::Result<Vec<u32>> {
            if off == 0
                || off
                    .checked_mul(SECTOR)
                    .is_none_or(|o| o.saturating_add(entries * 4) > len)
            {
                return Err(bad(format!(
                    "{name}: the grain directory lies outside the file"
                )));
            }
            let raw = pread_vec(&f, off * SECTOR, entries * 4, MAX_TABLE, "grain directory")?;
            Ok(raw.as_chunks::<4>().0.iter().map(|c| le32(c, 0)).collect())
        };
        let gd = match read_gd(h.gd) {
            Ok(g) => g,
            Err(e) if h.flags & 2 != 0 => read_gd(h.rgd).map_err(|_| e)?,
            Err(e) => return Err(e),
        };
        Ok((
            Sparse {
                f,
                len,
                grain: h.grain * SECTOR,
                gtes: h.gtes,
                gd,
                compressed,
                gt_cache: Vec::new(),
                grain_cache: None,
            },
            h,
        ))
    }

    /// The grain table entry of grain `g`.
    fn gte(&mut self, g: u64) -> io::Result<u32> {
        let gdi = (g / self.gtes) as usize;
        let Some(&gt) = self.gd.get(gdi) else {
            return Ok(0);
        };
        if gt == 0 {
            return Ok(0);
        }
        if let Some(i) = self.gt_cache.iter().position(|(k, _)| *k == gt) {
            return Ok(self.gt_cache[i].1[(g % self.gtes) as usize]);
        }
        let off = u64::from(gt) * SECTOR;
        if off >= self.len {
            return Err(bad(format!(
                "grain table {gdi} lies beyond the end of the file"
            )));
        }
        let mut raw = vec![0u8; (self.gtes * 4) as usize];
        pread_lax(&self.f, off, &mut raw)?;
        let t: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| le32(c, 0)).collect();
        let v = t[(g % self.gtes) as usize];
        if self.gt_cache.len() >= 64 {
            self.gt_cache.remove(0);
        }
        self.gt_cache.push((gt, t));
        Ok(v)
    }

    /// Reads within grain `g` from `inner`: `Ok(false)` when not allocated.
    fn read(&mut self, g: u64, inner: u64, out: &mut [u8]) -> io::Result<bool> {
        let e = self.gte(g)?;
        if e == 0 {
            return Ok(false);
        }
        if e == 1 {
            out.fill(0);
            return Ok(true);
        }
        let at = u64::from(e) * SECTOR;
        if !self.compressed {
            pread_lax(&self.f, at + inner, out)?;
            return Ok(true);
        }
        if self.grain_cache.as_ref().is_none_or(|(k, _)| *k != g) {
            let mut m = [0u8; 12];
            if at + 12 > self.len {
                return Err(bad(format!("grain {g} lies beyond the end of the file")));
            }
            pread(&self.f, at, &mut m)?;
            let clen = u64::from(le32(&m, 8));
            if clen == 0 || clen > MAX_CHUNK || at + 12 + clen > self.len {
                return Err(bad(format!(
                    "grain {g}: compressed size {clen} is not valid"
                )));
            }
            let mut c = vec![0u8; clen as usize];
            pread(&self.f, at + 12, &mut c)?;
            let want = self.grain as usize;
            let mut d = flate2::read::ZlibDecoder::new(&c[..]);
            let mut v = vec![0u8; want];
            let mut got = 0;
            while got < want {
                match d.read(&mut v[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) => return Err(bad(format!("grain {g}: deflate: {e}"))),
                }
            }
            // The last grain of a disk may be short; the rest reads as zeros.
            v[got..].fill(0);
            self.grain_cache = Some((g, v));
        }
        let v = self
            .grain_cache
            .as_ref()
            .map_or(&[][..], |(_, v)| v.as_slice());
        out.copy_from_slice(&v[inner as usize..inner as usize + out.len()]);
        Ok(true)
    }
}

fn open_file(p: &Path) -> io::Result<(File, u64)> {
    let m = std::fs::metadata(p)?;
    if !m.is_file() {
        return Err(bad(format!("extent {} is not a regular file", p.display())));
    }
    Ok((File::open(p)?, m.len()))
}

fn extent_path(dir: &Path, name: &str) -> PathBuf {
    let n = name.replace('\\', "/");
    let p = Path::new(&n);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    dir.join(p)
}

impl Vmdk {
    /// Opens the VMDK at `path` (a sparse extent or a text descriptor); `depth`
    /// counts the parent levels above it.
    pub fn open(path: &Path, depth: usize) -> io::Result<Vmdk> {
        let (f, len) = open_file(path)?;
        let mut head = [0u8; 512];
        pread_lax(&f, 0, &mut head)?;
        if head.starts_with(COWD) {
            return Err(unsupported(
                "an ESX vmfsSparse (COWD) extent: not supported; convert it with \
                 vmkfstools or qemu-img first",
            ));
        }
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut notes = Vec::new();
        let mut fields = Vec::new();
        let (desc, own): (Option<Descriptor>, Option<(Sparse, Header)>) = if head.starts_with(MAGIC)
        {
            let name = path.display().to_string();
            let (s, h) = Sparse::open(f, len, &name)?;
            let d = if h.desc_off > 0 && h.desc_size > 0 && h.desc_size * SECTOR <= MAX_DESCRIPTOR {
                let mut t = vec![0u8; (h.desc_size * SECTOR) as usize];
                pread_lax(&s.f, h.desc_off * SECTOR, &mut t)?;
                let end = t.iter().position(|&c| c == 0).unwrap_or(t.len());
                Some(parse_descriptor(&String::from_utf8_lossy(&t[..end]))?)
            } else {
                None
            };
            (d, Some((s, h)))
        } else {
            if len > MAX_DESCRIPTOR {
                return Err(bad("a text descriptor larger than 1 MiB"));
            }
            let mut t = vec![0u8; len as usize];
            pread(&f, 0, &mut t)?;
            (Some(parse_descriptor(&String::from_utf8_lossy(&t))?), None)
        };
        let mut extents = Vec::new();
        let mut own = own;
        let variant;
        let mut parent_hint = None;
        match desc {
            Some(d) if !d.extents.is_empty() => {
                variant = if d.create_type.is_empty() {
                    "sparse".to_string()
                } else {
                    d.create_type.clone()
                };
                if matches!(
                    d.create_type.as_str(),
                    "vmfsRaw"
                        | "vmfsRawDeviceMap"
                        | "vmfsPassthroughRawDeviceMap"
                        | "fullDevice"
                        | "partitionedDevice"
                ) {
                    return Err(unsupported(format!(
                        "createType {} maps a physical device, which is not read",
                        d.create_type
                    )));
                }
                parent_hint = d.parent_hint.clone();
                fields.extend(d.fields.iter().cloned());
                let mut start = 0u64;
                for e in &d.extents {
                    let kind = match e.kind.as_str() {
                        _ if e.access == "NOACCESS" => {
                            notes.push(format!(
                                "an extent of {} sectors is NOACCESS: read as zeros",
                                e.sectors
                            ));
                            Kind::Zero
                        }
                        "ZERO" => Kind::Zero,
                        "FLAT" | "VMFS" => {
                            let name = e
                                .file
                                .as_deref()
                                .ok_or_else(|| bad("a FLAT extent without a file"))?;
                            let p = extent_path(&dir, name);
                            let (ef, _) = open_file(&p).map_err(|err| {
                                io::Error::new(err.kind(), format!("extent {}: {err}", p.display()))
                            })?;
                            Kind::Flat {
                                f: ef,
                                offset: e.offset.saturating_mul(SECTOR),
                            }
                        }
                        "SPARSE" => {
                            let name = e
                                .file
                                .as_deref()
                                .ok_or_else(|| bad("a SPARSE extent without a file"))?;
                            let p = extent_path(&dir, name);
                            // The embedded descriptor names the file itself (perhaps
                            // under an older name).
                            let same = std::fs::canonicalize(&p).ok()
                                == std::fs::canonicalize(path).ok()
                                || (!p.exists() && d.extents.len() == 1);
                            let s = if same && own.is_some() {
                                own.take().map(|(s, _)| s)
                            } else {
                                None
                            };
                            let s = match s {
                                Some(s) => s,
                                None => {
                                    let (ef, elen) = open_file(&p).map_err(|err| {
                                        io::Error::new(
                                            err.kind(),
                                            format!("extent {}: {err}", p.display()),
                                        )
                                    })?;
                                    Sparse::open(ef, elen, &p.display().to_string())?.0
                                }
                            };
                            Kind::Sparse(Box::new(s))
                        }
                        "VMFSSPARSE" | "SESPARSE" => {
                            return Err(unsupported(format!(
                                "{} extents (ESXi snapshots) are not supported; convert with \
                                 vmkfstools or qemu-img first",
                                e.kind
                            )))
                        }
                        k => return Err(unsupported(format!("extent type {k} is not supported"))),
                    };
                    extents.push(Extent {
                        start,
                        sectors: e.sectors,
                        kind,
                    });
                    start = start
                        .checked_add(e.sectors)
                        .filter(|&s| s < 1 << 52)
                        .ok_or_else(|| bad("extents add up to an implausible size"))?;
                }
            }
            _ => {
                let (s, h) = own
                    .take()
                    .ok_or_else(|| bad("a descriptor without extents"))?;
                variant = if h.flags & (1 << 17) != 0 {
                    "streamOptimized".into()
                } else {
                    "monolithicSparse".into()
                };
                extents.push(Extent {
                    start: 0,
                    sectors: h.capacity,
                    kind: Kind::Sparse(Box::new(s)),
                });
            }
        }
        let size = extents.last().map_or(0, |e| (e.start + e.sectors) * SECTOR);
        fields.insert(0, ("virtual size".into(), size.to_string()));
        fields.push(("extents".into(), extents.len().to_string()));
        if let Some(Extent {
            kind: Kind::Sparse(s),
            ..
        }) = extents.iter().find(|e| matches!(e.kind, Kind::Sparse(_)))
        {
            fields.push(("grain size".into(), s.grain.to_string()));
            if s.compressed {
                fields.push(("grains".into(), "compressed (deflate)".into()));
            }
        }
        let mut v = Vmdk {
            extents,
            size,
            parent: None,
            variant,
            fields,
            parents: Vec::new(),
            notes,
        };
        if let Some(hint) = parent_hint.filter(|h| !h.is_empty()) {
            v.fields.push(("parent".into(), hint.clone()));
            let Some(pp) = resolve_parent(path, &hint) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the parent disk '{hint}' is not found; put it beside the child"),
                ));
            };
            let b = Backing::open(&pp, depth + 1)?;
            v.parents = b.chain.clone();
            v.parent = Some(b);
        }
        Ok(v)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Vmdk,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: self.variant.clone(),
            fields: self.fields.clone(),
            parents: self.parents.clone(),
            notes: self.notes.clone(),
        }
    }
}

impl Decoder for Vmdk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if want == 0 {
            return Ok(0);
        }
        let sector = off / SECTOR;
        let i = self
            .extents
            .partition_point(|e| e.start + e.sectors <= sector)
            .min(self.extents.len() - 1);
        let e = &mut self.extents[i];
        let rel = off - e.start * SECTOR;
        let ext_end = e.sectors * SECTOR;
        let mut n = (ext_end.saturating_sub(rel) as usize)
            .min(want)
            .max(1)
            .min(want);
        let have = match &mut e.kind {
            Kind::Zero => {
                buf[..n].fill(0);
                true
            }
            Kind::Flat { f, offset } => {
                let at = *offset + rel;
                pread_lax(f, at, &mut buf[..n])?;
                true
            }
            Kind::Sparse(s) => {
                let g = rel / s.grain;
                let inner = rel % s.grain;
                n = n.min((s.grain - inner) as usize);
                s.read(g, inner, &mut buf[..n])?
            }
        };
        if !have {
            match self.parent.as_mut() {
                Some(p) => p.read_at(off, &mut buf[..n])?,
                None => buf[..n].fill(0),
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;

    /// A monolithic sparse extent: grain 8 sectors (4 KiB), 4 entries per
    /// grain table; `grains` are (grain index, data); compressed with markers
    /// when `stream`.
    fn sparse(
        capacity: u64,
        grains: &[(u64, Vec<u8>)],
        stream: bool,
        desc: Option<&str>,
    ) -> Vec<u8> {
        let grain = 8u64;
        let gtes = 4u64;
        let ngt = capacity.div_ceil(grain).div_ceil(gtes);
        let mut out = vec![0u8; 512];
        out[..4].copy_from_slice(MAGIC);
        out[4..8].copy_from_slice(&(if stream { 3u32 } else { 1 }).to_le_bytes());
        let flags: u32 = 1 | if stream { (1 << 16) | (1 << 17) } else { 0 };
        out[8..12].copy_from_slice(&flags.to_le_bytes());
        out[12..20].copy_from_slice(&capacity.to_le_bytes());
        out[20..28].copy_from_slice(&grain.to_le_bytes());
        out[44..48].copy_from_slice(&(gtes as u32).to_le_bytes());
        out[73] = b'\n';
        out[74] = b' ';
        out[75] = b'\r';
        out[76] = b'\n';
        if stream {
            out[77..79].copy_from_slice(&1u16.to_le_bytes());
        }
        if let Some(d) = desc {
            let mut t = d.as_bytes().to_vec();
            t.resize(t.len().div_ceil(512) * 512, 0);
            out[28..36].copy_from_slice(&1u64.to_le_bytes());
            out[36..44].copy_from_slice(&((t.len() / 512) as u64).to_le_bytes());
            out.extend_from_slice(&t);
        }
        let gd_sector = out.len() as u64 / 512;
        out.resize(out.len() + (ngt as usize * 4).div_ceil(512) * 512, 0);
        let gt_first = out.len() as u64 / 512;
        for k in 0..ngt {
            let p = (gd_sector * 512 + k * 4) as usize;
            let v = (gt_first + k) as u32;
            out[p..p + 4].copy_from_slice(&v.to_le_bytes());
        }
        out.resize(out.len() + ngt as usize * 512, 0);
        for (g, d) in grains {
            let at = out.len() as u64 / 512;
            if stream {
                let mut z =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                std::io::Write::write_all(&mut z, d).unwrap();
                let c = z.finish().unwrap();
                out.extend_from_slice(&(g * grain).to_le_bytes());
                out.extend_from_slice(&(c.len() as u32).to_le_bytes());
                out.extend_from_slice(&c);
            } else {
                let mut d = d.clone();
                d.resize((grain * 512) as usize, 0);
                out.extend_from_slice(&d);
            }
            out.resize(out.len().div_ceil(512) * 512, 0);
            let p = ((gt_first + g / gtes) * 512 + (g % gtes) * 4) as usize;
            out[p..p + 4].copy_from_slice(&(at as u32).to_le_bytes());
        }
        if stream {
            // GD_AT_END in the header, the real one in a footer.
            let mut foot = out[..512].to_vec();
            foot[56..64].copy_from_slice(&gd_sector.to_le_bytes());
            out[56..64].copy_from_slice(&GD_AT_END.to_le_bytes());
            out.extend_from_slice(&[0u8; 512]); // footer marker
            out.extend_from_slice(&foot);
            out.extend_from_slice(&[0u8; 512]); // end-of-stream marker
        } else {
            out[56..64].copy_from_slice(&gd_sector.to_le_bytes());
        }
        out
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
            .collect()
    }

    fn read_all(p: &Path) -> Vec<u8> {
        let (_, mut r) = open(p).unwrap().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn sparse_and_stream() {
        let d = tmp("vm1");
        let a = pattern(4096, 1);
        let b = pattern(4096, 2);
        for stream in [false, true] {
            let img = sparse(80, &[(1, a.clone()), (6, b.clone())], stream, None);
            let p = d.join(format!("s{stream}.vmdk"));
            std::fs::write(&p, &img).unwrap();
            let v = read_all(&p);
            assert_eq!(v.len(), 80 * 512);
            assert!(v[..4096].iter().all(|&x| x == 0));
            assert_eq!(&v[4096..8192], &a[..]);
            assert_eq!(&v[6 * 4096..7 * 4096], &b[..]);
            let (info, _) = open(&p).unwrap().unwrap();
            assert_eq!(
                info.variant,
                if stream {
                    "streamOptimized"
                } else {
                    "monolithicSparse"
                }
            );
        }
    }

    #[test]
    fn descriptor_with_flat_zero_and_parent() {
        let d = tmp("vm2");
        let flat = pattern(8 * 512, 9);
        std::fs::write(d.join("base-flat.vmdk"), &flat).unwrap();
        std::fs::write(
            d.join("base.vmdk"),
            "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\n\
             createType=\"monolithicFlat\"\n\nRW 8 FLAT \"base-flat.vmdk\" 0\nRW 8 ZERO\n",
        )
        .unwrap();
        let v = read_all(&d.join("base.vmdk"));
        assert_eq!(&v[..4096], &flat[..]);
        assert!(v[4096..].iter().all(|&x| x == 0));
        // A child with one grain of its own; the rest from base.vmdk.
        let g = pattern(4096, 44);
        let child = sparse(
            16,
            &[(1, g.clone())],
            false,
            Some(
                "# Disk DescriptorFile\nversion=1\nCID=1\nparentCID=fffffffe\n\
                 createType=\"monolithicSparse\"\nparentFileNameHint=\"base.vmdk\"\n\
                 RW 16 SPARSE \"child.vmdk\"\n",
            ),
        );
        std::fs::write(d.join("child.vmdk"), &child).unwrap();
        let v = read_all(&d.join("child.vmdk"));
        assert_eq!(&v[..4096], &flat[..]);
        assert_eq!(&v[4096..], &g[..]);
        let (info, _) = open(&d.join("child.vmdk")).unwrap().unwrap();
        assert_eq!(info.parents.len(), 1);
    }

    #[test]
    fn cowd_is_refused() {
        let d = tmp("vm3");
        let mut b = vec![0u8; 2048];
        b[..4].copy_from_slice(COWD);
        std::fs::write(d.join("c.vmdk"), &b).unwrap();
        let e = open(&d.join("c.vmdk")).err().unwrap().to_string();
        assert!(e.contains("COWD"), "{e}");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("vm4");
        for stream in [false, true] {
            let good = sparse(
                64,
                &[(1, pattern(4096, 3)), (5, pattern(4096, 4))],
                stream,
                None,
            );
            for (i, m) in mutations(&good, 31 + stream as u64, 300)
                .into_iter()
                .enumerate()
            {
                let p = d.join(format!("m{i}.vmdk"));
                std::fs::write(&p, &m).unwrap();
                if let Ok(Some((info, mut r))) = open(&p) {
                    let mut buf = vec![0u8; 1 << 16];
                    let mut left = info.size.min(1 << 20);
                    while left > 0 {
                        match r.read(&mut buf[..left.min(1 << 16) as usize]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => left -= n as u64,
                        }
                    }
                }
                let _ = std::fs::remove_file(&p);
            }
        }
        let text = b"# Disk DescriptorFile\nRW 99999999999999 FLAT \"/nonexistent\" 0\n";
        for m in mutations(text, 5, 200) {
            let p = d.join("t.vmdk");
            std::fs::write(&p, &m).unwrap();
            let _ = open(&p);
        }
    }
}
