// SPDX-License-Identifier: GPL-3.0-or-later
//! Container formats that hold a plain image: Apple UDIF (`.dmg`), Microsoft VHD and
//! VHDX, UltraISO ISZ, AaruFormat, and the virtual-machine and forensic disk formats
//! QEMU qcow2, VMware VMDK, VirtualBox VDI and EWF/E01. Each is decoded on the fly into the plain byte
//! stream it stores (a disc image, or a disk image), read-only.
//!
//! - [`detect`] recognises a container by its signature, never by its name.
//! - [`open`] gives the decoded stream as a seekable reader and a description.
//! - [`open_reader`] gives the decoded stream when the file is a container and the
//!   file itself otherwise; [`crate::source::FileSource`] reads through it, so every
//!   disc command (inspect, convert, the virtual drive) sees the plain image.
//! - [`decode_to`] writes the decoded stream to a new file.
//! - [`check`] verifies the checksums the container stores.
//!
//! Hostile input: every table size is checked against the file size and a fixed cap
//! before anything is allocated, every decompressed chunk against its declared size
//! (and a cap), and reads past the declared end return nothing.
//!
//! Provenance: original code. The formats are cited in their modules
//! ([`crate::dmg`], [`crate::vhd`], [`crate::vhdx`], [`crate::isz`], [`crate::aaruf`],
//! [`crate::qcow2`], [`crate::vmdk`], [`crate::vdi`], [`crate::ewf`]).

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::FormatError;
use crate::fsio::{self, Outputs};
use crate::{aaruf, dmg, ewf, isz, qcow2, vdi, vhd, vhdx, vmdk};

/// A seekable reader that can move to another thread.
pub trait ReadSeekSend: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeekSend for T {}

/// A boxed seekable reader: a decoded container or a plain file.
pub type Reader = Box<dyn ReadSeekSend>;

/// Largest decompressed chunk accepted (any format).
pub const MAX_CHUNK: u64 = 64 << 20;

/// Largest table (block map, chunk list, metadata) read into memory.
pub const MAX_TABLE: u64 = 256 << 20;

/// A container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerKind {
    /// Apple UDIF disk image (`.dmg`): `koly` trailer and `blkx` chunk tables.
    Dmg,
    /// Microsoft Virtual Hard Disk (fixed, dynamic, differencing).
    Vhd,
    /// Microsoft VHDX.
    Vhdx,
    /// UltraISO compressed ISO.
    Isz,
    /// AaruFormat (versions 1 and 2).
    Aaru,
    /// QEMU copy-on-write disk, version 2 or 3.
    Qcow2,
    /// VMware virtual disk (sparse extents, or a descriptor with its extents).
    Vmdk,
    /// VirtualBox virtual disk image.
    Vdi,
    /// Expert Witness Compression Format (EnCase `.E01`, one or more segments).
    Ewf,
}

impl ContainerKind {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            ContainerKind::Dmg => "dmg",
            ContainerKind::Vhd => "vhd",
            ContainerKind::Vhdx => "vhdx",
            ContainerKind::Isz => "isz",
            ContainerKind::Aaru => "aaruformat",
            ContainerKind::Qcow2 => "qcow2",
            ContainerKind::Vmdk => "vmdk",
            ContainerKind::Vdi => "vdi",
            ContainerKind::Ewf => "e01",
        }
    }
}

/// A description of an opened container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerInfo {
    /// Format.
    pub kind: ContainerKind,
    /// The file.
    pub path: String,
    /// Bytes in the file.
    pub file_bytes: u64,
    /// Bytes of the decoded image.
    pub size: u64,
    /// Variant (`fixed`, `dynamic`, `differencing`, `UDZO`, ...).
    pub variant: String,
    /// Format-specific facts, in display order.
    pub fields: Vec<(String, String)>,
    /// Parent images (differencing disks), nearest first.
    pub parents: Vec<String>,
    /// Observations.
    pub notes: Vec<String>,
}

/// One checksum the container stores, and whether the data matches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChecksumCheck {
    /// What it covers.
    pub what: String,
    /// Algorithm.
    pub algorithm: String,
    /// Stored value (hex).
    pub stored: String,
    /// Computed value (hex).
    pub computed: String,
    /// Whether they match.
    pub ok: bool,
}

/// The result of [`check`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    /// The container.
    pub info: ContainerInfo,
    /// Every stored checksum.
    pub checks: Vec<ChecksumCheck>,
    /// Bytes decoded (the whole image is decoded once).
    pub decoded: u64,
    /// Whether every chunk decoded and every checksum matched.
    pub ok: bool,
}

/// Progress of a long operation: bytes done of total. Returning `false` cancels.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64) -> bool;

/// Random access to the decoded stream of a container.
pub(crate) trait Decoder: Send {
    /// Bytes of the decoded stream.
    fn size(&self) -> u64;
    /// Fills `buf` from `off` (which is below `size`); returns the bytes given
    /// (at least one unless `buf` is empty).
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// A [`Decoder`] as a `Read + Seek` stream.
pub(crate) struct Stream<D> {
    d: D,
    pos: u64,
}

impl<D: Decoder> Stream<D> {
    pub(crate) fn new(d: D) -> Self {
        Stream { d, pos: 0 }
    }
}

impl<D: Decoder> Read for Stream<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.d.size();
        if self.pos >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (size - self.pos).min(buf.len() as u64) as usize;
        let n = self.d.read_at(self.pos, &mut buf[..want])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<D: Decoder> Seek for Stream<D> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let size = self.d.size() as i128;
        let p = match to {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(o) => size + o as i128,
            SeekFrom::Current(o) => self.pos as i128 + o as i128,
        };
        if p < 0 || p > u64::MAX as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start of the image",
            ));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// `read_exact` at an absolute offset of a file, without moving a shared cursor.
pub(crate) fn pread(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, off)
}

/// Reads `len` bytes at `off`, refusing more than `cap`.
pub(crate) fn pread_vec(f: &File, off: u64, len: u64, cap: u64, what: &str) -> io::Result<Vec<u8>> {
    if len > cap {
        return Err(bad(format!(
            "{what} of {len} bytes is larger than the {cap} accepted"
        )));
    }
    let mut v = vec![0u8; len as usize];
    pread(f, off, &mut v)?;
    Ok(v)
}

/// An `InvalidData` error.
pub(crate) fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// A writer into a `Vec` that fails once more than `cap` bytes are written.
pub(crate) struct Bounded {
    pub(crate) buf: Vec<u8>,
    cap: usize,
}

impl Bounded {
    pub(crate) fn new(cap: usize) -> Self {
        Bounded {
            buf: Vec::with_capacity(cap.min(1 << 20)),
            cap,
        }
    }
}

impl Write for Bounded {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len() + data.len() > self.cap {
            return Err(bad(format!(
                "a chunk decompresses to more than its declared {} bytes",
                self.cap
            )));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads all of `r` into a buffer of exactly `want` bytes; more or less is an error.
pub(crate) fn read_exactly(mut r: impl Read, want: usize, what: &str) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; want];
    let mut got = 0;
    while got < want {
        match r.read(&mut out[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(bad(format!("{what}: {e}"))),
        }
    }
    if got < want {
        return Err(bad(format!(
            "{what}: decompressed to {got} bytes, {want} expected"
        )));
    }
    let mut one = [0u8; 1];
    loop {
        match r.read(&mut one) {
            Ok(0) => break,
            Ok(_) => {
                return Err(bad(format!(
                    "{what}: decompresses to more than the {want} bytes expected"
                )))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Trailing garbage after a complete stream is tolerated.
            Err(_) => break,
        }
    }
    Ok(out)
}

/// A file's first and last 512 bytes (fewer when it is shorter).
fn ends(f: &File, len: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let n = len.min(512);
    let mut head = vec![0u8; n as usize];
    pread(f, 0, &mut head)?;
    let mut tail = vec![0u8; n as usize];
    pread(f, len - n, &mut tail)?;
    Ok((head, tail))
}

/// The container format of `path`, from its signature; `None` for anything else.
pub fn detect(path: &Path) -> Result<Option<ContainerKind>, FormatError> {
    let m = fsio::regular_input(path)?;
    let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    detect_file(&f, m.len()).map_err(|e| FormatError::io("cannot read", path, e))
}

fn detect_file(f: &File, len: u64) -> io::Result<Option<ContainerKind>> {
    if len < 8 {
        return Ok(None);
    }
    let (head, tail) = ends(f, len)?;
    if head.starts_with(aaruf::MAGIC) {
        return Ok(Some(ContainerKind::Aaru));
    }
    if head.starts_with(isz::MAGIC) {
        return Ok(Some(ContainerKind::Isz));
    }
    if head.starts_with(vhdx::MAGIC) {
        return Ok(Some(ContainerKind::Vhdx));
    }
    if head.starts_with(qcow2::MAGIC) {
        return Ok(Some(ContainerKind::Qcow2));
    }
    if vmdk::is_vmdk(&head) {
        return Ok(Some(ContainerKind::Vmdk));
    }
    if vdi::is_vdi(&head) {
        return Ok(Some(ContainerKind::Vdi));
    }
    if ewf::is_ewf(&head) {
        return Ok(Some(ContainerKind::Ewf));
    }
    if tail.len() == 512 && dmg::is_trailer(&tail) {
        return Ok(Some(ContainerKind::Dmg));
    }
    if tail.len() == 512 && vhd::is_footer(&tail) {
        return Ok(Some(ContainerKind::Vhd));
    }
    Ok(None)
}

/// Opens the container at `path`: its description and the decoded stream.
/// `Ok(None)` when the file is not a container.
pub fn open(path: &Path) -> Result<Option<(ContainerInfo, Reader)>, FormatError> {
    let Some(kind) = detect(path)? else {
        return Ok(None);
    };
    open_kind(path, kind).map(Some)
}

/// Opens `path` as a container of `kind`.
pub fn open_kind(path: &Path, kind: ContainerKind) -> Result<(ContainerInfo, Reader), FormatError> {
    let m = fsio::regular_input(path)?;
    let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
    let wrap = |e: io::Error| match e.kind() {
        io::ErrorKind::Unsupported => FormatError::Unsupported(format!("{}: {e}", path.display())),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
            FormatError::Layout(format!("{} ({}): {e}", path.display(), kind.name()))
        }
        _ => FormatError::io("cannot read", path, e),
    };
    let (mut info, r): (ContainerInfo, Reader) = match kind {
        ContainerKind::Dmg => {
            let d = dmg::Dmg::open(f, m.len()).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Vhd => {
            let d = vhd::Vhd::open(path, f, m.len(), 0).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Vhdx => {
            let d = vhdx::Vhdx::open(path, f, m.len(), 0).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Isz => {
            let d = isz::Isz::open(f, m.len()).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Aaru => {
            let d = aaruf::Aaru::open(f, m.len()).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Qcow2 => {
            let d = qcow2::Qcow2::open(path, f, m.len(), 0).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Vmdk => {
            let d = vmdk::Vmdk::open(path, 0).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Vdi => {
            let d = vdi::Vdi::open(path, f, m.len(), 0).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
        ContainerKind::Ewf => {
            let d = ewf::Ewf::open(path).map_err(wrap)?;
            (d.info(), Box::new(Stream::new(d)))
        }
    };
    info.path = path.display().to_string();
    info.file_bytes = m.len();
    Ok((info, r))
}

/// The decoded stream when `path` is a container, the file itself otherwise.
/// The size is the stream's length.
pub fn open_reader(path: &Path) -> Result<(Reader, u64), FormatError> {
    match open(path)? {
        Some((info, r)) => Ok((r, info.size)),
        None => {
            let m = fsio::regular_input(path)?;
            let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
            Ok((Box::new(BufReader::with_capacity(1 << 16, f)), m.len()))
        }
    }
}

/// The disc layout of a container's decoded stream, as an [`crate::Image`]:
/// one track of raw 2352-byte sectors when the stream starts with a sync pattern
/// and is a whole number of them, otherwise one Mode 1 track of 2048-byte sectors
/// (as for an ISO file). A hard-disk image (VHD, VHDX, a DMG of a disk) gets the
/// same 2048-byte view, with a note. `Ok(None)` when `path` is not a container.
pub fn open_image(path: &Path) -> Result<Option<crate::Image>, FormatError> {
    use crate::layout::{ImageFile, SectorFormat, TrackMode};
    use drivesalvage_cdsector::layout::SYNC;
    use drivesalvage_cdsector::{analyze, Mode, SECTOR_SIZE};

    let Some((info, mut r)) = open(path)? else {
        return Ok(None);
    };
    let format = match info.kind {
        ContainerKind::Dmg => crate::Format::Dmg,
        ContainerKind::Vhd => crate::Format::Vhd,
        ContainerKind::Vhdx => crate::Format::Vhdx,
        ContainerKind::Isz => crate::Format::Isz,
        ContainerKind::Aaru => crate::Format::Aaru,
        ContainerKind::Qcow2 => crate::Format::Qcow2,
        ContainerKind::Vmdk => crate::Format::Vmdk,
        ContainerKind::Vdi => crate::Format::Vdi,
        ContainerKind::Ewf => crate::Format::Ewf,
    };
    let mut notes = vec![format!(
        "{} container ({}): {} bytes decoded on the fly from {} stored",
        info.kind.name().to_ascii_uppercase(),
        info.variant,
        info.size,
        info.file_bytes
    )];
    notes.extend(info.notes.iter().cloned());
    let mut first = [0u8; SECTOR_SIZE];
    let have = info.size >= SECTOR_SIZE as u64 && r.read_exact(&mut first).is_ok();
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let file = ImageFile::binary(&name, path.to_path_buf(), info.size);
    // An AaruFormat CD carries its track table.
    let aaru_cd = if info.kind == ContainerKind::Aaru {
        let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
        let tracks = aaruf::cd_tracks(&f, info.file_bytes).unwrap_or_default();
        if tracks.is_empty() {
            None
        } else {
            let l = aaruf::cd_layout(file.clone(), &tracks, info.size / SECTOR_SIZE as u64);
            if l.is_none() {
                notes.push(
                    "the track table does not give a consistent layout: tracks inferred".into(),
                );
            }
            l
        }
    } else {
        None
    };
    let layout = if let Some(l) = aaru_cd {
        l
    } else if have && info.size % SECTOR_SIZE as u64 == 0 && first[..12] == SYNC {
        let mode = match analyze(&first).mode {
            Some(Mode::Mode2Formless | Mode::Mode2Form1 | Mode::Mode2Form2) => TrackMode::Mode2,
            _ => TrackMode::Mode1,
        };
        notes.push(format!(
            "the decoded image holds raw 2352-byte sectors: one {} track inferred",
            mode.name()
        ));
        crate::iso::single_track(file, mode, SectorFormat::Raw2352, &mut notes)?
    } else {
        if matches!(
            info.kind,
            ContainerKind::Vhd
                | ContainerKind::Vhdx
                | ContainerKind::Qcow2
                | ContainerKind::Vmdk
                | ContainerKind::Vdi
                | ContainerKind::Ewf
        ) {
            notes.push(
                "a virtual or forensic disk image: shown as one track of 2048-byte sectors; use `convert \
                 --to raw` for the plain disk image"
                    .into(),
            );
        }
        crate::iso::layout(file, &mut notes)?
    };
    Ok(Some(crate::Image {
        format,
        path: path.to_path_buf(),
        layout,
        notes,
        container: crate::Container::default(),
    }))
}

/// The parent files of a differencing disk (none for anything else).
pub fn parents_of(path: &Path) -> Vec<PathBuf> {
    match open(path) {
        Ok(Some((info, _))) => info.parents.iter().map(PathBuf::from).collect(),
        _ => Vec::new(),
    }
}

/// What [`decode_to`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DecodeReport {
    /// The container.
    pub info: ContainerInfo,
    /// The plain image written.
    pub output: String,
    /// Bytes written.
    pub bytes: u64,
}

fn copy_all(
    r: &mut Reader,
    w: &mut impl Write,
    size: u64,
    out: &Path,
    progress: Progress,
) -> Result<u64, FormatError> {
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done < size {
        let want = (size - done).min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want]).map_err(|e| FormatError::Io {
            context: format!("cannot decode at byte {done}"),
            error: e,
        })?;
        if n == 0 {
            return Err(FormatError::Layout(format!(
                "the decoded image ends at byte {done} of {size}"
            )));
        }
        fsio::write_all(w, &buf[..n], out)?;
        done += n as u64;
        if !progress(done, size) {
            return Err(FormatError::Refused(format!(
                "cancelled at byte {done} of {size}; nothing was kept"
            )));
        }
    }
    Ok(done)
}

/// Decodes the container `input` into the new plain file `out` (replaced only with
/// `force`, never an input). The output appears only when complete.
pub fn decode_to(
    input: &Path,
    out: &Path,
    force: bool,
    progress: Progress,
) -> Result<DecodeReport, FormatError> {
    let (info, mut r) = open(input)?.ok_or_else(|| {
        FormatError::Unsupported(format!(
            "{} is not a DMG, VHD, VHDX, ISZ, AaruFormat, qcow2, VMDK, VDI or E01 container",
            input.display()
        ))
    })?;
    let mut inputs = vec![input.to_path_buf()];
    inputs.extend(info.parents.iter().map(PathBuf::from));
    fsio::check_outputs(&[out.to_path_buf()], &inputs, force)?;
    let mut outs = Outputs::new(force);
    let mut w = outs.create(out)?;
    let bytes = copy_all(&mut r, &mut w, info.size, out, progress)?;
    Outputs::finish(w, out)?;
    outs.commit()?;
    Ok(DecodeReport {
        info,
        output: out.display().to_string(),
        bytes,
    })
}

/// Decodes the whole container once and checks every checksum it stores.
pub fn check(path: &Path, progress: Progress) -> Result<CheckReport, FormatError> {
    let kind = detect(path)?.ok_or_else(|| {
        FormatError::Unsupported(format!(
            "{} is not a DMG, VHD, VHDX, ISZ, AaruFormat, qcow2, VMDK, VDI or E01 container",
            path.display()
        ))
    })?;
    let (info, mut r) = open_kind(path, kind)?;
    let mut checks = Vec::new();
    let decoded = match kind {
        ContainerKind::Dmg => {
            let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
            let m = fsio::regular_input(path)?;
            let mut d = dmg::Dmg::open(f, m.len())
                .map_err(|e| FormatError::Layout(format!("{}: {e}", path.display())))?;
            d.check(&mut checks, progress)
                .map_err(|e| FormatError::Layout(format!("{}: {e}", path.display())))?
        }
        ContainerKind::Aaru => {
            let f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
            let m = fsio::regular_input(path)?;
            let mut d = aaruf::Aaru::open(f, m.len())
                .map_err(|e| FormatError::Layout(format!("{}: {e}", path.display())))?;
            let n = d
                .check(&mut checks, progress)
                .map_err(|e| FormatError::Layout(format!("{}: {e}", path.display())))?;
            // Every sector is decoded once as well, through the stream.
            let mut sink = io::sink();
            match copy_all(&mut r, &mut sink, info.size, Path::new("-"), &mut |_, _| {
                true
            }) {
                Ok(_) => {}
                Err(e) => checks.push(ChecksumCheck {
                    what: "sector stream".into(),
                    algorithm: "decode".into(),
                    stored: format!("{} bytes", info.size),
                    computed: e.to_string(),
                    ok: false,
                }),
            }
            n
        }
        ContainerKind::Ewf => {
            let d = ewf::Ewf::open(path)
                .map_err(|e| FormatError::Layout(format!("{}: {e}", path.display())))?;
            d.check(&mut r, info.size, &mut checks, progress)?
        }
        _ => {
            let mut sink = io::sink();
            copy_all(&mut r, &mut sink, info.size, Path::new("-"), progress)?
        }
    };
    let ok = checks.iter().all(|c| c.ok);
    Ok(CheckReport {
        info,
        checks,
        decoded,
        ok,
    })
}

/// Like [`pread`], but bytes past the end of the file read as zeros (a
/// truncated image).
pub(crate) fn pread_lax(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut got = 0;
    while got < buf.len() {
        match f.read_at(&mut buf[got..], off + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf[got..].fill(0);
    Ok(())
}

/// A backing (parent) image of a copy-on-write disk: a qcow2, VMDK or VDI
/// file opened one level deeper, another container, or a raw file.
pub(crate) struct Backing {
    r: Reader,
    size: u64,
    /// The path, then its own parents.
    pub(crate) chain: Vec<String>,
}

/// Deepest chain of backing files followed (qcow2, VMDK, VDI).
pub(crate) const MAX_BACKING_DEPTH: usize = 16;

impl Backing {
    /// Opens `path` as the backing file at `depth` (1 for the user's file's
    /// parent).
    pub(crate) fn open(path: &Path, depth: usize) -> io::Result<Backing> {
        if depth > MAX_BACKING_DEPTH {
            return Err(bad(format!(
                "more than {MAX_BACKING_DEPTH} levels of backing files"
            )));
        }
        let m = std::fs::metadata(path)?;
        if !m.is_file() {
            return Err(bad(format!(
                "backing file {} is not a regular file",
                path.display()
            )));
        }
        let f = File::open(path)?;
        let kind = detect_file(&f, m.len())?;
        let mut chain = vec![path.display().to_string()];
        let (r, size): (Reader, u64) = match kind {
            Some(ContainerKind::Qcow2) => {
                let d = qcow2::Qcow2::open(path, f, m.len(), depth)?;
                chain.extend(d.info().parents);
                (Box::new(Stream::new(d)), 0)
            }
            Some(ContainerKind::Vmdk) => {
                let d = vmdk::Vmdk::open(path, depth)?;
                chain.extend(d.info().parents);
                (Box::new(Stream::new(d)), 0)
            }
            Some(ContainerKind::Vdi) => {
                let d = vdi::Vdi::open(path, f, m.len(), depth)?;
                chain.extend(d.info().parents);
                (Box::new(Stream::new(d)), 0)
            }
            Some(k) => {
                let (info, r) = open_kind(path, k).map_err(|e| bad(e.to_string()))?;
                chain.extend(info.parents);
                (r, info.size)
            }
            None => (Box::new(f), m.len()),
        };
        let mut b = Backing { r, size, chain };
        if b.size == 0 {
            b.size = b.r.seek(SeekFrom::End(0))?;
        }
        Ok(b)
    }

    /// Fills `buf` from `off`; past the backing file's end: zeros.
    pub(crate) fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        buf.fill(0);
        if off >= self.size {
            return Ok(());
        }
        let n = (self.size - off).min(buf.len() as u64) as usize;
        self.r.seek(SeekFrom::Start(off))?;
        let mut got = 0;
        while got < n {
            match self.r.read(&mut buf[got..n]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Adler-32 (RFC 1950 section 8.2).
pub(crate) fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for c in data.chunks(5552) {
        for &x in c {
            a += u32::from(x);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// Resolves a parent path named inside a differencing disk: relative names are
/// taken from the child's directory; a Windows path keeps only its relative form
/// (backslashes as separators). The parent must be a regular file.
pub(crate) fn resolve_parent(child: &Path, name: &str) -> Option<PathBuf> {
    let dir = child.parent().unwrap_or(Path::new("."));
    let n = name.trim_end_matches('\0').replace('\\', "/");
    let n = n.strip_prefix("file://").unwrap_or(&n).to_string();
    let mut cands = Vec::new();
    let p = Path::new(&n);
    if p.is_absolute() {
        cands.push(p.to_path_buf());
    } else if n.len() > 2 && n.as_bytes()[1] == b':' {
        // "C:/dir/x.vhd": not reachable on this system; try the file name beside
        // the child.
    } else {
        cands.push(dir.join(n.trim_start_matches("./")));
    }
    if let Some(leaf) = Path::new(&n).file_name() {
        cands.push(dir.join(leaf));
    }
    cands.into_iter().find(|c| c.is_file())
}

/// Hex of `b`.
pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A GUID in its registry form (the first three fields little-endian).
pub(crate) fn guid_le(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{}-{}",
        b[3],
        b[2],
        b[1],
        b[0],
        b[5],
        b[4],
        b[7],
        b[6],
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

/// Big-endian readers over a slice (callers check the length first).
pub(crate) fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}
pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
pub(crate) fn be64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_be_bytes(a)
}
pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

#[cfg(test)]
pub(crate) mod testutil {
    //! Deterministic hostile-input loops shared by the format tests.

    /// A small xorshift generator.
    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        pub fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// Variants of `good`: every truncation point on a coarse grid, single bit
    /// flips, and 32/64-bit fields overwritten with huge values.
    pub fn mutations(good: &[u8], seed: u64, count: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let step = (good.len() / 64).max(1);
        for cut in (0..good.len()).step_by(step) {
            out.push(good[..cut].to_vec());
        }
        let mut rng = Rng(seed | 1);
        for _ in 0..count {
            let mut v = good.to_vec();
            match rng.below(3) {
                0 => {
                    let i = rng.below(v.len());
                    v[i] ^= 1 << rng.below(8);
                }
                1 => {
                    let i = rng.below(v.len().saturating_sub(8).max(1));
                    for b in v.iter_mut().skip(i).take(8) {
                        *b = 0xFF;
                    }
                }
                _ => {
                    let i = rng.below(v.len().saturating_sub(4).max(1));
                    let x = rng.next().to_le_bytes();
                    for (k, b) in v.iter_mut().skip(i).take(4).enumerate() {
                        *b = x[k];
                    }
                }
            }
            out.push(v);
        }
        out
    }
}
