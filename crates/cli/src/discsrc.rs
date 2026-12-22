// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening the input of the `disc` commands: an image of 2048-byte sectors
//! (ISO, data view, also inside DMG/VHD/VHDX/ISZ), a disc image format (cue
//! sheet, CloneCD `.ccd`/`.img`, CHD, MDS/MDF, NRG, CDI) or a bare raw
//! `.bin`/`.img` of 2352-byte sectors. Raw sectors are read through the
//! 2048-byte view of [`drivesalvage_discfs::xa`], plus the disc's session
//! layout from the image itself or from `--layout` (cue, CCD or a `.dsr`
//! project).
//!
//! Provenance: original code over `drivesalvage-formats` (cue / CCD
//! parsing), `drivesalvage-dsr` (project manifest) and `drivesalvage-discfs`.
//! Everything is opened read-only, inputs only after `stat` shows regular
//! files.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use drivesalvage_discfs::xa::{RawFile, RawSource, RawStats, UserView, RAW, SYNC};
use drivesalvage_discfs::{BadRanges, DiscImage, SessionSpec};
use drivesalvage_formats::container::Reader;
use drivesalvage_formats::layout::SectorFormat;
use drivesalvage_formats::source::{Content, SectorSource};
use drivesalvage_formats::userdata::UserData;
use drivesalvage_formats::DiscLayout;
use drivesalvage_image::mapfile::BlockStatus;

use crate::files::regular_input;

/// What to open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceArgs {
    /// The image (or cue sheet / CCD file).
    pub image: PathBuf,
    /// Its ddrescue mapfile (of the data file for a raw image).
    pub map: Option<PathBuf>,
    /// Image position of disc sector 0 (2048-byte images only).
    pub offset: u64,
    /// Treat a bare image as raw 2352-byte sectors.
    pub raw: bool,
    /// LBA of a bare raw image's first sector.
    pub first_lba: i64,
    /// A cue sheet, CCD file or `.dsr` project giving the session layout.
    pub layout: Option<PathBuf>,
}

/// Raw sectors from a disc image format (cue, CCD, CHD, MDS, NRG, CDI).
/// Unstored and missing sectors read as unrecovered.
pub struct LayoutSource {
    src: Box<dyn SectorSource>,
    range: (i64, i64),
}

impl RawSource for LayoutSource {
    fn lba_range(&self) -> (i64, i64) {
        self.range
    }

    fn read_sector(&mut self, lba: i64, buf: &mut [u8; RAW as usize]) -> io::Result<bool> {
        let s = match self.src.read(lba) {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        match s.content {
            Content::Raw(b) => buf.copy_from_slice(&b[..]),
            // Stored without the raw fields: rebuild the sync, header and
            // body so the sector classifies as what it is.
            Content::User2048(v) => {
                buf.fill(0);
                buf[..12].copy_from_slice(&SYNC);
                buf[15] = 1;
                buf[16..16 + v.len().min(2048)].copy_from_slice(&v[..v.len().min(2048)]);
            }
            Content::Mode2Body(v) => {
                buf.fill(0);
                buf[..12].copy_from_slice(&SYNC);
                buf[15] = 2;
                let n = v.len().min(2336);
                buf[16..16 + n].copy_from_slice(&v[..n]);
            }
            Content::Unstored | Content::Missing => return Ok(false),
        }
        Ok(true)
    }
}

/// A raw source of either kind.
pub enum AnyRaw {
    /// A bare raw file.
    File(RawFile<Reader>),
    /// A cue / CCD image.
    Layout(Box<LayoutSource>),
}

impl RawSource for AnyRaw {
    fn lba_range(&self) -> (i64, i64) {
        match self {
            AnyRaw::File(f) => f.lba_range(),
            AnyRaw::Layout(l) => l.lba_range(),
        }
    }

    fn read_sector(&mut self, lba: i64, buf: &mut [u8; RAW as usize]) -> io::Result<bool> {
        match self {
            AnyRaw::File(f) => f.read_sector(lba, buf),
            AnyRaw::Layout(l) => l.read_sector(lba, buf),
        }
    }
}

/// The reader under the [`DiscImage`]: the image file itself, or the
/// 2048-byte view of a raw image.
pub enum Src {
    /// An image of 2048-byte sectors (the file, or a container's decoded
    /// stream).
    Plain(Reader),
    /// A raw CD image.
    Raw(Box<UserView<AnyRaw>>),
    /// The user data of a disc image format that stores only 2048-byte
    /// sectors (a DVD CHD, a MODE1/2048 cue sheet).
    User(Box<UserData>),
}

impl Read for Src {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Src::Plain(f) => f.read(buf),
            Src::Raw(v) => v.read(buf),
            Src::User(u) => u.read(buf),
        }
    }
}

impl Seek for Src {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Src::Plain(f) => f.seek(to),
            Src::Raw(v) => v.seek(to),
            Src::User(u) => u.seek(to),
        }
    }
}

/// An opened input.
pub struct Opened {
    /// The image as the file system readers see it.
    pub img: DiscImage<Src>,
    /// How the mapfile was applied, for the human output.
    pub map_note: String,
    /// `iso` (2048-byte sectors), `cue`, `ccd` or `raw`.
    pub format: &'static str,
    /// Sector kinds of a raw image.
    pub raw: Option<RawStats>,
    /// Sessions from the image's own layout or `--layout`.
    pub layout: Option<Vec<SessionSpec>>,
}

fn ext(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether a bare image (or a container's stream) looks raw: a multiple of
/// 2352 bytes with a sync pattern at sector 16 (where the volume descriptors
/// are).
fn looks_raw(f: &mut Reader) -> bool {
    let Ok(len) = f.seek(SeekFrom::End(0)) else {
        return false;
    };
    if len % RAW != 0 || len < 17 * RAW {
        return false;
    }
    let mut b = [0u8; 12];
    f.seek(SeekFrom::Start(16 * RAW)).is_ok() && f.read_exact(&mut b).is_ok() && b == SYNC
}

/// Rescued byte ranges of a mapfile.
fn good_ranges(map: &Path) -> Result<Vec<(u64, u64)>, String> {
    let m = crate::map::load(map)?;
    let mut g: Vec<(u64, u64)> = m
        .blocks
        .iter()
        .filter(|b| b.status == BlockStatus::Finished)
        .map(|b| (b.pos, b.end()))
        .collect();
    g.sort_unstable();
    Ok(g)
}

/// Sessions of a laid-out image: each starts at its first track's index 01.
fn layout_sessions(l: &DiscLayout) -> Vec<SessionSpec> {
    l.sessions
        .iter()
        .filter_map(|s| {
            let t = l.tracks.get(s.first_track)?;
            Some(SessionSpec {
                number: u32::from(s.number),
                start: t.start().max(0) as u64,
                end: (s.leadout > 0).then_some(s.leadout as u64),
            })
        })
        .collect()
}

/// The session layout from a cue sheet, CCD file or `.dsr` project.
pub fn read_layout(p: &Path) -> Result<Vec<SessionSpec>, String> {
    if p.is_dir() {
        let m = drivesalvage_dsr::project::load_manifest(p)
            .map_err(|e| format!("cannot read the project {}: {e}", p.display()))?;
        let l = m
            .layout
            .ok_or_else(|| format!("{}: the project records no disc layout", p.display()))?;
        let mut out = Vec::new();
        for s in &l.sessions {
            let start = l
                .tracks
                .iter()
                .filter(|t| t.session == s.number)
                .map(|t| t.start)
                .min();
            if let Some(start) = start {
                out.push(SessionSpec {
                    number: u32::from(s.number),
                    start: start.max(0) as u64,
                    end: s.leadout.map(|x| x.max(0) as u64),
                });
            }
        }
        return Ok(out);
    }
    let img = drivesalvage_formats::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(layout_sessions(&img.layout))
}

/// Open the input. `cancel(done, total)` is polled while a raw image is
/// classified; returning `true` stops.
pub fn open(a: &SourceArgs, cancel: &mut dyn FnMut(u64, u64) -> bool) -> Result<Opened, String> {
    regular_input("image", &a.image)?;
    let e = ext(&a.image);
    let sibling = |x: &str| {
        a.image.with_extension(x).is_file()
            || a.image.with_extension(x.to_ascii_uppercase()).is_file()
    };
    // Disc image formats: their unreadable areas come from the image itself.
    // A CloneCD .img given with a mapfile (or --raw) is read as a bare raw
    // file instead.
    let laid_out = matches!(e.as_str(), "cue" | "ccd" | "chd" | "mds" | "nrg" | "cdi")
        || (e == "mdf" && sibling("mds"))
        || (e == "img" && sibling("ccd") && a.map.is_none() && !a.raw);
    if laid_out && (a.map.is_some() || a.offset != 0) {
        return Err(format!(
            "--map and --offset apply to a plain image of 2048-byte sectors or a bare raw \
             image; {} is a disc image format whose unreadable areas come from the image \
             itself (give its raw data file with --raw and the mapfile, or convert it with \
             `convert --to iso`)",
            a.image.display()
        ));
    }
    // A DMG, VHD, VHDX or ISZ container is read through its decoder; its
    // stream may hold 2048-byte or raw sectors.
    let mut stream: Option<Reader> = None;
    let raw = if laid_out {
        true
    } else {
        let (mut r, container): (Reader, bool) =
            match drivesalvage_formats::container::open(&a.image)
                .map_err(|e| format!("cannot open image {}: {e}", a.image.display()))?
            {
                Some((_, r)) => (r, true),
                None => {
                    let f = File::open(&a.image)
                        .map_err(|e| format!("cannot open image {}: {e}", a.image.display()))?;
                    (Box::new(BufReader::with_capacity(1 << 16, f)), false)
                }
            };
        let raw = a.raw
            || ((container || matches!(e.as_str(), "bin" | "img" | "raw")) && looks_raw(&mut r));
        r.seek(SeekFrom::Start(0))
            .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
        stream = Some(r);
        raw
    };
    let mut layout = match &a.layout {
        Some(p) => Some(read_layout(p)?),
        None => None,
    };
    if !raw {
        let Some(f) = stream.take() else {
            return Err(format!("cannot open image {}", a.image.display()));
        };
        let (bad, map_note) = match &a.map {
            Some(m) => {
                let map = crate::map::load(m)?;
                (
                    BadRanges::from_mapfile(&map, a.offset),
                    m.display().to_string(),
                )
            }
            None => (
                BadRanges::new(),
                "none (every sector is assumed rescued)".to_string(),
            ),
        };
        let img = DiscImage::new(Src::Plain(f), a.offset, bad)
            .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
        return Ok(Opened {
            img,
            map_note,
            format: "iso",
            raw: None,
            layout,
        });
    }
    if a.offset != 0 {
        return Err(
            "--offset applies to images of 2048-byte sectors; a raw image starts at \
                    --first-lba instead"
                .into(),
        );
    }
    let good = a.map.as_deref().map(good_ranges).transpose()?;
    let mut map_note = match &a.map {
        Some(m) => format!("{} (of the raw sectors)", m.display()),
        None => "none (every sector is assumed rescued)".to_string(),
    };
    let (src, format) = if laid_out {
        let opened = drivesalvage_formats::open(&a.image)
            .map_err(|e| format!("cannot open image {}: {e}", a.image.display()))?;
        let l = &opened.layout;
        if layout.is_none() {
            layout = Some(layout_sessions(l));
        }
        let name = opened.format.name();
        map_note = format!(
            "none; {name} image: audio tracks, gaps and sectors no file stores read as \
             unreadable"
        );
        if l.tracks.iter().all(|t| t.format == SectorFormat::User2048) {
            // Only 2048-byte sectors are stored: no raw sectors to classify.
            let u = UserData::new(&opened)
                .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
            let bad = BadRanges::from_sectors(u.unreadable().iter().copied());
            let img = DiscImage::new(Src::User(Box::new(u)), 0, bad)
                .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
            return Ok(Opened {
                img,
                map_note,
                format: name,
                raw: None,
                layout,
            });
        }
        let first = l.tracks.iter().map(|t| t.first).min().unwrap_or(0);
        let end = l.tracks.iter().map(|t| t.end).max().unwrap_or(0);
        let src = opened
            .source()
            .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
        (
            AnyRaw::Layout(Box::new(LayoutSource {
                src,
                range: (first, end),
            })),
            name,
        )
    } else {
        let Some(f) = stream.take() else {
            return Err(format!("cannot open image {}", a.image.display()));
        };
        let rf = RawFile::new(f, a.first_lba, good)
            .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
        (AnyRaw::File(rf), "raw")
    };
    let view = UserView::new(src, cancel).map_err(|e| {
        if e.kind() == io::ErrorKind::Interrupted {
            "cancelled".to_string()
        } else {
            format!("cannot read image {}: {e}", a.image.display())
        }
    })?;
    let stats = view.stats().clone();
    let bad = view.bad();
    let img = DiscImage::new(Src::Raw(Box::new(view)), 0, bad)
        .map_err(|e| format!("cannot read image {}: {e}", a.image.display()))?;
    Ok(Opened {
        img,
        map_note,
        format,
        raw: Some(stats),
        layout,
    })
}
