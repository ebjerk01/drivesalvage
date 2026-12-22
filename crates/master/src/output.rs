// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading and writing a planned image.
//!
//! [`ImageReader`] presents the image as a `Read + Seek` stream without building
//! it: metadata comes from the plan, file data from the sources as it is read,
//! zeros for gaps. Writing streams it to a temporary file next to the output and
//! renames it into place when complete (`drivesalvage-formats::fsio`).
//!
//! Output safety: an output is never inside a directory the tree was read from,
//! never one of the input files (by path, through symbolic links, or as a hard
//! link), and never replaces an existing file without `force`. Nothing is ever
//! written to a disc or device here.
//!
//! BIN/CUE output: one Mode 1 track of 2352-byte sectors (sync, header with the
//! MSF address, user data, EDC and ECC computed by `drivesalvage-cdsector` from
//! ECMA-130) and a cue sheet with `TRACK 01 MODE1/2352`, `INDEX 01 00:00:00`
//! (the CDRWIN cue sheet format as documented publicly).
//!
//! Provenance: original code.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use drivesalvage_cdsector::{build_sector, Mode, Msf, SECTOR_SIZE};
use drivesalvage_formats::convert::MAX_CD_LBA;
use drivesalvage_formats::fsio::{self, Outputs};

use crate::bytes::SECTOR;
use crate::error::MasterError;
use crate::plan::{Content, Plan};
use crate::tree::Source;

/// How far writing has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Bytes written.
    pub done: u64,
    /// Bytes in total.
    pub total: u64,
}

/// What was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// Output files.
    pub outputs: Vec<PathBuf>,
    /// Bytes written in total.
    pub bytes: u64,
}

/// The image as a byte stream.
pub struct ImageReader<'a> {
    plan: &'a Plan,
    pos: u64,
    file: Option<(usize, fs::File)>,
}

fn changed(p: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {what} since the tree was read", p.display()),
    )
}

impl ImageReader<'_> {
    fn data(&mut self, d: usize, rel: u64, buf: &mut [u8]) -> io::Result<()> {
        let plan = self.plan;
        let item = &plan.data[d];
        let have = if rel < item.size {
            ((item.size - rel).min(buf.len() as u64)) as usize
        } else {
            0
        };
        if have > 0 {
            match &item.source {
                Source::Path(p) => {
                    if self.file.as_ref().map(|f| f.0) != Some(d) {
                        let f = fs::File::open(p)?;
                        let m = f.metadata()?;
                        if !m.is_file() || m.len() != item.size {
                            return Err(changed(p, "size or type changed"));
                        }
                        self.file = Some((d, f));
                    }
                    let f = &mut self.file.as_mut().expect("opened above").1;
                    f.seek(SeekFrom::Start(rel))?;
                    f.read_exact(&mut buf[..have]).map_err(|e| {
                        if e.kind() == io::ErrorKind::UnexpectedEof {
                            changed(p, "shrank")
                        } else {
                            e
                        }
                    })?;
                }
                Source::Bytes(b) => {
                    buf[..have].copy_from_slice(&b[rel as usize..rel as usize + have]);
                }
                Source::Sparse(s) => s.read_at(rel, &mut buf[..have]),
            }
        }
        buf[have..].fill(0);
        if let Some((off, patch)) = &item.patch {
            let (ps, pe) = (*off, off + patch.len() as u64);
            let (bs, be) = (rel, rel + buf.len() as u64);
            let (s, e) = (ps.max(bs), pe.min(be));
            if s < e {
                buf[(s - bs) as usize..(e - bs) as usize]
                    .copy_from_slice(&patch[(s - ps) as usize..(e - ps) as usize]);
            }
        }
        Ok(())
    }
}

impl Read for ImageReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.plan.size_bytes();
        if self.pos >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - self.pos) as usize;
        let buf = &mut buf[..want];
        let pos = self.pos;
        let regions = &self.plan.regions;
        let sector = pos / SECTOR;
        let i = regions.partition_point(|r| r.start + r.sectors <= sector);
        let n = match regions.get(i) {
            Some(r) if r.start * SECTOR <= pos => {
                let rel = pos - r.start * SECTOR;
                let n = (buf.len() as u64).min(r.sectors * SECTOR - rel) as usize;
                match &r.content {
                    Content::Meta(b) => {
                        buf[..n].copy_from_slice(&b[rel as usize..rel as usize + n]);
                    }
                    Content::Data(d) => {
                        let d = *d;
                        self.data(d, rel, &mut buf[..n])?;
                    }
                }
                n
            }
            Some(r) => {
                let n = (buf.len() as u64).min(r.start * SECTOR - pos) as usize;
                buf[..n].fill(0);
                n
            }
            None => {
                buf.fill(0);
                buf.len()
            }
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ImageReader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let size = i128::from(self.plan.size_bytes());
        let new = match to {
            SeekFrom::Start(p) => i128::from(p),
            SeekFrom::End(o) => size + i128::from(o),
            SeekFrom::Current(o) => i128::from(self.pos) + i128::from(o),
        };
        let new = u64::try_from(new)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos = new;
        Ok(new)
    }
}

/// Fill `buf` as far as the reader goes.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Where an output would be: its directory resolved, plus its file name.
fn resolve(path: &Path) -> Result<PathBuf, MasterError> {
    let name = path
        .file_name()
        .ok_or_else(|| MasterError::Refused(format!("{} does not name a file", path.display())))?;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(dir).map_err(|e| MasterError::io("output directory", dir, e))?;
    Ok(dir.join(name))
}

impl Plan {
    /// The image as a `Read + Seek` stream.
    pub fn reader(&self) -> ImageReader<'_> {
        ImageReader {
            plan: self,
            pos: 0,
            file: None,
        }
    }

    /// Stream the image to `w`, calling `progress` about every MiB.
    pub fn write_to<W: Write>(
        &self,
        w: &mut W,
        progress: &mut dyn FnMut(Progress),
    ) -> io::Result<u64> {
        let total = self.size_bytes();
        let mut r = self.reader();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        while done < total {
            let n = fill(&mut r, &mut buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "image ended early",
                ));
            }
            w.write_all(&buf[..n])?;
            done += n as u64;
            progress(Progress { done, total });
        }
        Ok(done)
    }

    /// Refuse outputs inside a scanned directory, outputs that are inputs, and
    /// existing outputs without `force`.
    pub fn check_outputs(&self, outputs: &[PathBuf], force: bool) -> Result<(), MasterError> {
        for o in outputs {
            let t = resolve(o)?;
            if let Some(r) = self.roots.iter().find(|r| t.starts_with(r)) {
                return Err(MasterError::Refused(format!(
                    "output {} lies inside the source tree {}; write it elsewhere",
                    o.display(),
                    r.display()
                )));
            }
        }
        fsio::check_outputs(outputs, &self.input_paths(), force)?;
        Ok(())
    }

    /// Write an ISO image (2048-byte sectors) to `out`.
    pub fn write_iso(
        &self,
        out: &Path,
        force: bool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Written, MasterError> {
        self.check_outputs(&[out.to_path_buf()], force)?;
        let mut outs = Outputs::new(force);
        let mut w = outs.create(out)?;
        let n = self
            .write_to(&mut w, progress)
            .map_err(|e| MasterError::io("cannot write", out, e))?;
        Outputs::finish(w, out)?;
        outs.commit()?;
        Ok(Written {
            outputs: vec![out.to_path_buf()],
            bytes: n,
        })
    }

    /// The BIN file written next to a cue sheet.
    pub fn bin_path(cue: &Path) -> PathBuf {
        cue.with_extension("bin")
    }

    /// Write a cue sheet `cue` and its BIN file (one Mode 1 track, 2352-byte
    /// sectors). The image must fit a CD's address range.
    pub fn write_cue(
        &self,
        cue: &Path,
        force: bool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Written, MasterError> {
        let limit = (MAX_CD_LBA + 1) as u64;
        if self.total > limit {
            return Err(MasterError::TooLarge(format!(
                "{} sectors; a CD track holds at most {limit} (use ISO output)",
                self.total
            )));
        }
        let bin = Self::bin_path(cue);
        if bin == cue {
            return Err(MasterError::Refused(
                "the cue sheet must not end in .bin".into(),
            ));
        }
        let bin_name = bin
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.contains('"'))
            .ok_or_else(|| {
                MasterError::Refused(format!(
                    "{}: BIN name must be UTF-8 without quotes",
                    bin.display()
                ))
            })?
            .to_string();
        self.check_outputs(&[cue.to_path_buf(), bin.clone()], force)?;
        let mut outs = Outputs::new(force);
        let mut w = outs.create(&bin)?;
        let total = self.total * SECTOR_SIZE as u64;
        let mut r = self.reader();
        let mut user = vec![0u8; SECTOR as usize];
        let mut done = 0u64;
        for lba in 0..self.total {
            r.read_exact(&mut user)
                .map_err(|e| MasterError::io("cannot read the image for", &bin, e))?;
            let msf = Msf::from_lba(lba as i32)
                .ok_or_else(|| MasterError::TooLarge(format!("LBA {lba} has no CD address")))?;
            let raw = build_sector(Mode::Mode1, msf, &user)
                .map_err(|e| MasterError::Invalid(format!("sector {lba}: {e:?}")))?;
            w.write_all(&raw)
                .map_err(|e| MasterError::io("cannot write", &bin, e))?;
            done += SECTOR_SIZE as u64;
            if lba % 512 == 511 || lba + 1 == self.total {
                progress(Progress { done, total });
            }
        }
        Outputs::finish(w, &bin)?;
        let text =
            format!("FILE \"{bin_name}\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n");
        let mut c = outs.create(cue)?;
        c.write_all(text.as_bytes())
            .map_err(|e| MasterError::io("cannot write", cue, e))?;
        Outputs::finish(c, cue)?;
        outs.commit()?;
        Ok(Written {
            outputs: vec![cue.to_path_buf(), bin],
            bytes: done + text.len() as u64,
        })
    }
}
