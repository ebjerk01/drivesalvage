// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening an image from a path: format detection, control file parsing and the
//! files it names.
//!
//! - `.cue`: the cue sheet and the files it names (relative to its directory; a
//!   backslash is taken as a path separator; when a name is not found exactly, a
//!   unique case-insensitive match in the same directory is used, with a note).
//! - `.ccd`: the control file, `<stem>.img` and (optional) `<stem>.sub`.
//! - `.img`: the CloneCD set when `<stem>.ccd` exists, else a bare raw image.
//! - `.iso`: one Mode 1 track of 2048-byte sectors (a file of whole 2352-byte
//!   sectors that starts with a sync pattern is taken as raw instead, with a note).
//! - `.bin` without a cue sheet: one track, its type inferred from the first
//!   sector (sync pattern: data, mode from its header; otherwise audio).
//!
//! - `.chd`: a MAME CHD of a CD-ROM or DVD-ROM ([`crate::chd`]).
//! - `.mds`: an Alcohol 120% descriptor and the `.mdf` it names ([`crate::mds`]).
//! - `.nrg`: a Nero image ([`crate::nrg`]).
//! - `.cdi`: a DiscJuggler image ([`crate::cdi`]).
//! - `.mdx`, `.b5t`, `.b6t`: recognised and refused: no public documentation.
//!
//! Every file is `stat`ed and must be a regular file before it is opened, and is
//! only ever opened for reading.
//!
//! Provenance: original code.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_cdsector::layout::SYNC;
use drivesalvage_cdsector::{analyze, Mode, SECTOR_SIZE};

use crate::chd::{ChdInfo, ChdSource};
use crate::error::FormatError;
use crate::layout::{DiscLayout, FileKind, ImageFile, SectorFormat, TrackMode};
use crate::mds::Protection;
use crate::source::{FileSource, SectorSource};
use crate::{ccd, cdi, cue, fsio, iso, mds, nrg};

/// Largest control file (cue sheet, CCD) read.
pub const MAX_CONTROL_FILE: u64 = 4 << 20;

/// An image format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// CUE sheet with BIN (or WAVE) files.
    Cue,
    /// CloneCD CCD/IMG/SUB.
    Ccd,
    /// ISO: 2048-byte user data of one data track.
    Iso,
    /// A raw image without a control file.
    Bin,
    /// MAME CHD (CD-ROM or DVD-ROM).
    Chd,
    /// Alcohol 120% MDS/MDF.
    Mds,
    /// Nero NRG.
    Nrg,
    /// DiscJuggler CDI.
    Cdi,
    /// Apple UDIF disk image (decoded on the fly).
    Dmg,
    /// Microsoft VHD (decoded on the fly).
    Vhd,
    /// Microsoft VHDX (decoded on the fly).
    Vhdx,
    /// UltraISO compressed ISO (decoded on the fly).
    Isz,
    /// AaruFormat image (decoded on the fly).
    Aaru,
    /// QEMU qcow2 disk (decoded on the fly).
    Qcow2,
    /// VMware VMDK disk (decoded on the fly).
    Vmdk,
    /// VirtualBox VDI disk (decoded on the fly).
    Vdi,
    /// EWF/E01 forensic image (decoded on the fly).
    Ewf,
}

impl Format {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Format::Cue => "cue",
            Format::Ccd => "ccd",
            Format::Iso => "iso",
            Format::Bin => "bin",
            Format::Chd => "chd",
            Format::Mds => "mds",
            Format::Nrg => "nrg",
            Format::Cdi => "cdi",
            Format::Dmg => "dmg",
            Format::Vhd => "vhd",
            Format::Vhdx => "vhdx",
            Format::Isz => "isz",
            Format::Aaru => "aaruformat",
            Format::Qcow2 => "qcow2",
            Format::Vmdk => "vmdk",
            Format::Vdi => "vdi",
            Format::Ewf => "e01",
        }
    }
}

/// Container details beyond the layout.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Container {
    /// CHD header and metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chd: Option<ChdInfo>,
    /// The MDS media type code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mds_media_type: Option<u16>,
    /// Protection-significant data recorded in the image (grey: evidence only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
}

impl Container {
    /// Whether nothing is recorded.
    pub fn is_empty(&self) -> bool {
        *self == Container::default()
    }
}

/// An opened image: its layout and where it came from.
#[derive(Debug, Clone)]
pub struct Image {
    /// Format.
    pub format: Format,
    /// The path given (the control file, or the data file).
    pub path: PathBuf,
    /// Layout.
    pub layout: DiscLayout,
    /// Observations: guesses, skipped lines, inconsistencies.
    pub notes: Vec<String>,
    /// Container details (CHD header, MDS media type, recorded protection data).
    pub container: Container,
}

impl Image {
    /// Every file the image consists of (control file, data files, sub file).
    pub fn inputs(&self) -> Vec<PathBuf> {
        let mut v = vec![self.path.clone()];
        for f in self.layout.files.iter().chain(self.layout.sub.as_ref()) {
            if !v.contains(&f.path) {
                v.push(f.path.clone());
            }
        }
        // The parents of a differencing disk are inputs too.
        for p in crate::container::parents_of(&self.path) {
            if !v.contains(&p) {
                v.push(p);
            }
        }
        v
    }

    /// A sector source over the image's files, opened read-only.
    pub fn source(&self) -> Result<Box<dyn SectorSource>, FormatError> {
        match (self.format, &self.container.chd) {
            (Format::Chd, Some(info)) => Ok(Box::new(ChdSource::open(
                &self.path,
                self.layout.clone(),
                info.medium,
            )?)),
            _ => Ok(Box::new(FileSource::open(self.layout.clone())?)),
        }
    }
}

/// Reads a binary control file of at most `max` bytes.
fn read_binary(path: &Path, max: u64) -> Result<Vec<u8>, FormatError> {
    let m = fsio::regular_input(path)?;
    if m.len() > max {
        return Err(FormatError::Refused(format!(
            "{} is {} bytes, more than the {max} accepted for a control file",
            path.display(),
            m.len()
        )));
    }
    fs::read(path).map_err(|e| FormatError::io("cannot read", path, e))
}

fn ext_lower(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// A sibling of `p` with extension `ext`, in either case, if it exists.
fn sibling(p: &Path, ext: &str) -> Option<PathBuf> {
    [ext.to_string(), ext.to_ascii_uppercase()]
        .into_iter()
        .map(|e| p.with_extension(e))
        .find(|c| c.is_file())
}

/// Opens the image at `path`.
pub fn open(path: &Path) -> Result<Image, FormatError> {
    fsio::regular_input(path)?;
    // Containers (DMG, VHD, VHDX, ISZ, AaruFormat, qcow2, VMDK, VDI, E01) are
    // recognised by signature, not by name.
    if let Some(img) = crate::container::open_image(path)? {
        return Ok(img);
    }
    match ext_lower(path).as_str() {
        "cue" => open_cue(path),
        "ccd" => open_ccd(path),
        "img" => match sibling(path, "ccd") {
            Some(c) => open_ccd(&c),
            None => open_raw(path, Format::Bin),
        },
        "iso" => open_raw(path, Format::Iso),
        "chd" => open_chd(path),
        "mds" => open_mds(path),
        "mdf" => match sibling(path, "mds") {
            Some(m) => open_mds(&m),
            None => open_raw(path, Format::Bin),
        },
        "nrg" => open_nrg(path),
        "cdi" => open_cdi(path),
        "mdx" => Err(FormatError::Unsupported(format!(
            "{}: MDX (DAEMON Tools) has no public format documentation and is not read",
            path.display()
        ))),
        "b5t" | "b6t" | "b5i" | "b6i" => Err(FormatError::Unsupported(format!(
            "{}: BlindWrite B5T/B6T images have no public format documentation and are not \
             read",
            path.display()
        ))),
        // An Apple CD/DVD master is a plain image of 2048-byte sectors.
        "cdr" => open_raw(path, Format::Iso).map(|mut i| {
            i.notes
                .push("Apple .cdr master: read as a plain image of 2048-byte sectors".into());
            i
        }),
        _ => {
            if magic(path, b"MComprHD") {
                open_chd(path)
            } else if magic(path, mds::SIGNATURE) {
                open_mds(path)
            } else if nrg::detect(path) {
                open_nrg(path)
            } else {
                open_raw(path, Format::Bin)
            }
        }
    }
}

/// Whether the file starts with `sig`.
fn magic(path: &Path, sig: &[u8]) -> bool {
    let mut b = vec![0u8; sig.len()];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok()
        && b == sig
}

fn open_chd(path: &Path) -> Result<Image, FormatError> {
    let (layout, info, notes) = crate::chd::open(path)?;
    Ok(Image {
        format: Format::Chd,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container {
            chd: Some(info),
            ..Container::default()
        },
    })
}

fn open_mds(path: &Path) -> Result<Image, FormatError> {
    let data = read_binary(path, mds::MAX_MDS)?;
    let mut notes = Vec::new();
    let (layout, extra) = mds::parse(&data, path, &mut notes)?;
    Ok(Image {
        format: Format::Mds,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container {
            mds_media_type: Some(extra.media_type),
            protection: extra.protection,
            ..Container::default()
        },
    })
}

fn open_nrg(path: &Path) -> Result<Image, FormatError> {
    let mut notes = Vec::new();
    let layout = nrg::open(path, &mut notes)?;
    Ok(Image {
        format: Format::Nrg,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container::default(),
    })
}

fn open_cdi(path: &Path) -> Result<Image, FormatError> {
    let mut notes = Vec::new();
    let layout = cdi::open(path, &mut notes)?;
    Ok(Image {
        format: Format::Cdi,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container::default(),
    })
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn plain_file(path: &Path, name: &str) -> Result<ImageFile, FormatError> {
    let m = fsio::regular_input(path)?;
    Ok(ImageFile::binary(name, path.to_path_buf(), m.len()))
}

/// Where a cue FILE name points.
fn find_cue_file(dir: &Path, name: &str, notes: &mut Vec<String>) -> PathBuf {
    let rel = name.replace('\\', "/");
    let p = dir.join(&rel);
    if p.exists() {
        return p;
    }
    // Case-insensitive match of the last component, if unique.
    let (sub, leaf) = match rel.rsplit_once('/') {
        Some((d, l)) => (dir.join(d), l.to_string()),
        None => (dir.to_path_buf(), rel.clone()),
    };
    if let Ok(rd) = fs::read_dir(&sub) {
        let hits: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(&leaf))
            .map(|e| e.path())
            .collect();
        if hits.len() == 1 {
            notes.push(format!(
                "FILE {name}: not found as written; using {} (case differs)",
                hits[0].display()
            ));
            return hits[0].clone();
        }
    }
    p
}

fn open_cue(path: &Path) -> Result<Image, FormatError> {
    let text = fsio::read_text(path, MAX_CONTROL_FILE)?;
    let sheet = cue::parse(&text, &path.display().to_string())?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut notes: Vec<String> = sheet.warnings.clone();
    let mut files = Vec::new();
    for f in &sheet.files {
        let p = find_cue_file(&dir, &f.name, &mut notes);
        let m = fsio::regular_input(&p)?;
        let (data_offset, data_len) = match f.kind {
            FileKind::Wave => {
                let mut r = File::open(&p).map_err(|e| FormatError::io("cannot open", &p, e))?;
                crate::wave::locate(&mut r, m.len()).map_err(|e| {
                    FormatError::Unsupported(format!("WAVE file {}: {e}", p.display()))
                })?
            }
            _ => (0, m.len()),
        };
        if f.kind == FileKind::Motorola {
            notes.push(format!(
                "FILE {}: MOTOROLA (big-endian) audio is byte-swapped on reading",
                f.name
            ));
        }
        files.push(ImageFile {
            name: f.name.clone(),
            path: p,
            kind: f.kind.clone(),
            data_offset,
            data_len,
        });
    }
    let layout = cue::to_layout(&sheet, files, &mut notes)?;
    Ok(Image {
        format: Format::Cue,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container::default(),
    })
}

fn open_ccd(path: &Path) -> Result<Image, FormatError> {
    let text = fsio::read_text(path, MAX_CONTROL_FILE)?;
    let c = ccd::parse(&text, &path.display().to_string())?;
    let mut notes = c.warnings.clone();
    let img_path = sibling(path, "img").ok_or_else(|| {
        FormatError::Layout(format!(
            "{}: the main channel file {} is missing",
            path.display(),
            path.with_extension("img").display()
        ))
    })?;
    let img = plain_file(&img_path, &file_name(&img_path))?;
    let sub = match sibling(path, "sub") {
        Some(s) => Some(plain_file(&s, &file_name(&s))?),
        None => {
            notes.push("no .sub file: the image has no subchannel".into());
            None
        }
    };
    let layout = ccd::to_layout(&c, img, sub, &mut notes)?;
    if let Some(s) = &layout.sub {
        let want = layout.leadout().max(0) as u64 * 96;
        if s.data_len < want {
            notes.push(format!(
                "{} holds {} of {} sectors of subchannel",
                s.name,
                s.data_len / 96,
                want / 96
            ));
        }
    }
    Ok(Image {
        format: Format::Ccd,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container::default(),
    })
}

/// A data file without a control file (`.iso`, `.bin`, `.img` without `.ccd`).
fn open_raw(path: &Path, named: Format) -> Result<Image, FormatError> {
    let file = plain_file(path, &file_name(path))?;
    let len = file.data_len;
    let mut notes = Vec::new();
    let mut first = [0u8; SECTOR_SIZE];
    let have_first = {
        let mut f = File::open(path).map_err(|e| FormatError::io("cannot open", path, e))?;
        len >= SECTOR_SIZE as u64 && f.read_exact(&mut first).is_ok()
    };
    let raw_data = have_first && len % SECTOR_SIZE as u64 == 0 && first[..12] == SYNC;
    let (format, mode, sf) = if named == Format::Iso && !raw_data {
        (Format::Iso, TrackMode::Mode1, SectorFormat::User2048)
    } else if raw_data {
        let mode = match analyze(&first).mode {
            Some(Mode::Mode2Formless | Mode::Mode2Form1 | Mode::Mode2Form2) => TrackMode::Mode2,
            _ => TrackMode::Mode1,
        };
        notes.push(format!(
            "no control file: one {} track of raw 2352-byte sectors inferred from the first \
             sector",
            mode.name()
        ));
        (Format::Bin, mode, SectorFormat::Raw2352)
    } else if len % SECTOR_SIZE as u64 == 0 {
        notes.push("no control file and no sync pattern: one audio track inferred".into());
        (Format::Bin, TrackMode::Audio, SectorFormat::Raw2352)
    } else if len % 2048 == 0 {
        notes.push("no control file: one Mode 1 track of 2048-byte sectors inferred".into());
        (Format::Bin, TrackMode::Mode1, SectorFormat::User2048)
    } else {
        notes.push("no control file: taken as raw 2352-byte audio sectors".into());
        (Format::Bin, TrackMode::Audio, SectorFormat::Raw2352)
    };
    if named == Format::Iso && format == Format::Bin {
        notes.push(format!(
            "{} holds raw 2352-byte sectors, not an ISO image",
            path.display()
        ));
    }
    if format == Format::Bin {
        if let Some(c) = sibling(path, "cue") {
            notes.push(format!(
                "{} exists; open the cue sheet for the full layout",
                c.display()
            ));
        }
    }
    let layout = if format == Format::Iso {
        iso::layout(file, &mut notes)?
    } else {
        iso::single_track(file, mode, sf, &mut notes)?
    };
    Ok(Image {
        format,
        path: path.to_path_buf(),
        layout,
        notes,
        container: Container::default(),
    })
}
