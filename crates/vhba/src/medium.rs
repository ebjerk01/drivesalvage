// SPDX-License-Identifier: GPL-3.0-or-later
//! What a virtual drive holds: an image (any format `drivesalvage-formats`
//! opens) or a `.dsr` project, with optional faithful replay of captured
//! evidence, and the drive identity.
//!
//! A `.dsr` project is presented through its current resolution: a project of
//! 2048-byte sectors as its resolved image directly; a raw 2352-byte CD project
//! as BIN/CUE exported once into the user's cache directory (the project's
//! layout gives the tracks). Unless another replay is given, the resolution's
//! mapfile is replayed, so every sector the recovery did not get back fails as
//! UNRECOVERED READ ERROR, as it did on the original disc.
//!
//! Provenance: original code over `drivesalvage-vdrive`, `drivesalvage-formats`
//! and `drivesalvage-dsr`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use drivesalvage_dsr::{ExportKind, ExportPaths, Project};
use drivesalvage_formats::{iso, FileSource, ImageFile};
use drivesalvage_vdrive::{BlankMedia, DriveConfig, MediaKind, Medium, Replay, SampleChoice};

/// The INQUIRY vendor of a user's virtual drive.
pub const DEFAULT_VENDOR: &str = "DRVSALV";
/// The INQUIRY vendor every test uses (udev keeps it off the desktop).
pub const TEST_VENDOR: &str = "DSTEST";

/// A virtual drive's medium and identity, as stored in the daemon's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveSpec {
    /// Image file or `.dsr` directory (absolute).
    pub image: PathBuf,
    /// Captured evidence to replay: a sample store or a ddrescue mapfile
    /// (absolute). For a `.dsr` project, `None` replays its resolution's
    /// mapfile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<PathBuf>,
    /// `--sample`: rotate, N or seed:S.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<String>,
    /// `--media`: cd, cdr, dvd or bd; automatic when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    /// INQUIRY vendor.
    pub vendor: String,
    /// Unit serial number; derived from the slot when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Do not replay a `.dsr` project's mapfile (present it as resolved).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_replay: bool,
    /// `--recorder`: a writable recorder holding a blank disc of this kind
    /// (`cd-r`, `cd-rw`, `dvd-r`, `dvd+r`, `dvd+rw`, `bd-r`, `bd-re`, ...)
    /// instead of an image; `image` is unused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorder: Option<String>,
    /// `--save BASE`: where a recorder keeps its disc (`BASE.json`,
    /// `BASE.iso`, and for a CD `BASE.cue`/`BASE.bin`) when the tray opens,
    /// the disc is changed or the drive stops (absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<PathBuf>,
    /// `--dvd-copyright`: the copy-protection system a DVD reports in its
    /// copyright information (`css`, `cprm`, `none` or a hex CPST such as
    /// `0x03`). Detection tests only: nothing is scrambled and there are no
    /// keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dvd_copyright: Option<String>,
}

impl DriveSpec {
    /// A spec for `image` with the default vendor and nothing else.
    pub fn new(image: impl Into<PathBuf>) -> DriveSpec {
        DriveSpec {
            image: image.into(),
            replay: None,
            sample: None,
            media: None,
            vendor: DEFAULT_VENDOR.into(),
            serial: None,
            no_replay: false,
            recorder: None,
            save: None,
            dvd_copyright: None,
        }
    }

    /// The `--dvd-copyright` choice as a Copyright Protection System Type.
    pub fn dvd_cpst(&self) -> Result<Option<u8>, String> {
        let Some(c) = &self.dvd_copyright else {
            return Ok(None);
        };
        let v = match c.to_ascii_lowercase().as_str() {
            "none" => 0,
            "css" => 1,
            "cprm" => 2,
            h => h
                .strip_prefix("0x")
                .and_then(|x| u8::from_str_radix(x, 16).ok())
                .ok_or_else(|| {
                    format!(
                        "--dvd-copyright '{c}' (expected css, cprm, none or a hex value like 0x03)"
                    )
                })?,
        };
        Ok(Some(v))
    }

    /// A spec for a recorder holding a blank `media` disc, saved to `save`.
    pub fn recorder(media: &str, save: Option<PathBuf>) -> DriveSpec {
        let mut s = DriveSpec::new(PathBuf::new());
        s.recorder = Some(media.to_string());
        s.save = save;
        s
    }

    /// The recorder's blank media, `None` for an image drive.
    pub fn recorder_media(&self) -> Result<Option<BlankMedia>, String> {
        match &self.recorder {
            None => Ok(None),
            Some(m) => BlankMedia::parse(m).map(Some).ok_or_else(|| {
                format!(
                    "--recorder '{m}' (expected one of {})",
                    BlankMedia::ALL
                        .iter()
                        .map(|b| b.name().to_ascii_lowercase())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
        }
    }

    /// Checks the options and makes the paths absolute (the daemon runs
    /// elsewhere).
    pub fn normalised(mut self) -> Result<DriveSpec, String> {
        if self.recorder_media()?.is_some() {
            if self.replay.is_some() || self.sample.is_some() || self.media.is_some() {
                return Err(
                    "--recorder makes a blank disc: --replay, --sample and --media do not apply"
                        .into(),
                );
            }
            if let Some(s) = &self.save {
                self.save = Some(absolute_new(s)?);
            }
        } else if self.save.is_some() {
            return Err("--save keeps a recorder's disc; it needs --recorder MEDIA".into());
        } else {
            self.image = absolute(&self.image)?;
        }
        if let Some(r) = &self.replay {
            self.replay = Some(absolute(r)?);
        }
        self.sample_choice()?;
        self.media_kind()?;
        if self.dvd_cpst()?.is_some() && self.recorder.is_some() {
            return Err(
                "--dvd-copyright describes an image's DVD, not a recorder's blank disc".into(),
            );
        }
        let v = self.vendor.trim_end();
        if v.is_empty() || v.len() > 8 || !v.bytes().all(|b| (0x21..0x7f).contains(&b)) {
            return Err(format!(
                "vendor '{}' must be 1 to 8 printable ASCII characters without spaces",
                self.vendor
            ));
        }
        self.vendor = v.to_string();
        if let Some(s) = &self.serial {
            if s.is_empty() || s.len() > 32 || !s.bytes().all(|b| (0x21..0x7f).contains(&b)) {
                return Err(format!(
                    "serial '{s}' must be 1 to 32 printable ASCII characters"
                ));
            }
        }
        Ok(self)
    }

    pub fn sample_choice(&self) -> Result<SampleChoice, String> {
        match &self.sample {
            None => Ok(SampleChoice::Rotate),
            Some(s) => SampleChoice::parse(s)
                .ok_or_else(|| format!("--sample '{s}' (expected rotate, N or seed:N)")),
        }
    }

    pub fn media_kind(&self) -> Result<Option<MediaKind>, String> {
        match &self.media {
            None => Ok(None),
            Some(s) => MediaKind::parse(s)
                .map(Some)
                .ok_or_else(|| format!("--media '{s}' (expected cd, cdr, dvd or bd)")),
        }
    }

    /// The drive configuration: vendor, and a serial number that tells the
    /// drives apart (`DS` + slot).
    pub fn config(&self, slot: u32) -> DriveConfig {
        DriveConfig {
            vendor: self.vendor.clone(),
            serial: self
                .serial
                .clone()
                .unwrap_or_else(|| format!("DSVD{slot:04}")),
            ..DriveConfig::default()
        }
    }
}

fn absolute(p: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))
}

/// `p` made absolute when it need not exist yet (its directory must).
fn absolute_new(p: &Path) -> Result<PathBuf, String> {
    let name = p
        .file_name()
        .filter(|n| !n.is_empty() && *n != "..")
        .ok_or_else(|| format!("--save {}: give a file name", p.display()))?;
    let dir = match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| format!("--save {}: {}: {e}", p.display(), dir.display()))?;
    if !dir.is_dir() {
        return Err(format!(
            "--save {}: {} is not a directory",
            p.display(),
            dir.display()
        ));
    }
    Ok(dir.join(name))
}

/// Whether `p` is a `.dsr` project directory.
pub fn is_project(p: &Path) -> bool {
    p.is_dir() && p.join(drivesalvage_dsr::project::MANIFEST).is_file()
}

/// A loaded medium and what to tell the operator about it.
#[derive(Debug)]
pub struct Loaded {
    pub medium: Medium,
    /// Replay summary, `None` when off.
    pub replay: Option<String>,
    /// Notes from opening the image or project.
    pub notes: Vec<String>,
}

/// The cache directory for exported projects.
fn cache_dir() -> PathBuf {
    crate::paths::cache_home()
        .join("drivesalvage")
        .join("vdrive")
}

/// The resolved image and mapfile of a project, as an image path the formats
/// crate opens plus a mapfile, exporting a raw CD project to BIN/CUE once.
fn project_image(
    root: &Path,
    cache: &Path,
    notes: &mut Vec<String>,
) -> Result<(ImageSource, PathBuf), String> {
    let p = Project::open_read_only(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let r = p.manifest().resolved.clone().ok_or_else(|| {
        format!(
            "{} has no resolved image yet; run `drivesalvage dsr merge {}` first",
            root.display(),
            root.display()
        )
    })?;
    let file = |role: &str| -> Result<PathBuf, String> {
        let f = r
            .files
            .iter()
            .find(|f| f.role == role)
            .ok_or_else(|| format!("{}: the resolution has no {role} file", root.display()))?;
        p.path_of(&f.path).map_err(|e| e.to_string())
    };
    match r.sector_size {
        2048 => {
            if r.first_lba != 0 {
                return Err(format!(
                    "{}: the resolved image starts at LBA {}, not 0; export it with `dsr export` \
                     and mount the export",
                    root.display(),
                    r.first_lba
                ));
            }
            notes.push(format!(
                "project {} generation {}: resolved image of 2048-byte sectors",
                root.display(),
                r.generation
            ));
            Ok((ImageSource::Plain2048(file("image")?), file("mapfile")?))
        }
        2352 => {
            let name = root
                .file_name()
                .map(|n| {
                    n.to_string_lossy()
                        .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
                })
                .unwrap_or_else(|| "project".into());
            // The directory name carries the project's identity and generation, so
            // a newer resolution exports afresh.
            let dir = cache.join(format!(
                "{name}-{:08x}-gen{:06}",
                crc32(root.as_os_str().as_encoded_bytes()),
                r.generation
            ));
            let cue = dir.join("disc.cue");
            let map = dir.join("disc.map");
            if !(cue.is_file() && map.is_file() && dir.join("disc.bin").is_file()) {
                let tmp = dir.with_extension(format!("tmp{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&tmp);
                std::fs::create_dir_all(&tmp)
                    .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
                let paths = ExportPaths {
                    image: tmp.join("disc.cue"),
                    mapfile: tmp.join("disc.map"),
                };
                if let Err(e) = p.export(ExportKind::Cue, &paths) {
                    let _ = std::fs::remove_dir_all(&tmp);
                    return Err(format!("{}: cannot export BIN/CUE: {e}", root.display()));
                }
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::rename(&tmp, &dir)
                    .map_err(|e| format!("cannot move {} into place: {e}", tmp.display()))?;
            }
            notes.push(format!(
                "project {} generation {}: served from its BIN/CUE export in {}",
                root.display(),
                r.generation,
                dir.display()
            ));
            Ok((ImageSource::Path(cue), map))
        }
        n => Err(format!(
            "{}: a project of {n}-byte sectors cannot be presented as a disc",
            root.display()
        )),
    }
}

/// CRC-32 (ISO-HDLC) of a path, to name cache directories.
fn crc32(b: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &x in b {
        c ^= u32::from(x);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

enum ImageSource {
    /// Opened by the formats crate.
    Path(PathBuf),
    /// A plain image of 2048-byte sectors whatever its name.
    Plain2048(PathBuf),
}

/// Does the slow part of opening ahead of time: a raw CD `.dsr` project is
/// exported to the cache. A drive changing its disc calls this before the
/// bridge thread opens the medium, so the kernel's commands are not held up.
pub fn prepare(spec: &DriveSpec) -> Result<(), String> {
    if is_project(&spec.image) {
        project_image(&spec.image, &cache_dir(), &mut Vec::new())?;
    }
    Ok(())
}

/// Opens the spec's medium and replay. Never writes to the image, project or
/// evidence (a raw CD project is exported once into the cache directory).
pub fn open(spec: &DriveSpec) -> Result<Loaded, String> {
    open_with_cache(spec, &cache_dir())
}

/// [`open`] with the cache directory for exported raw CD projects given.
pub fn open_with_cache(spec: &DriveSpec, cache: &Path) -> Result<Loaded, String> {
    let kind = spec.media_kind()?;
    let mut notes = Vec::new();
    let (src, project_map) = if is_project(&spec.image) {
        let (s, m) = project_image(&spec.image, cache, &mut notes)?;
        (s, Some(m))
    } else if spec.image.is_dir() {
        return Err(format!(
            "{} is a directory but not a .dsr project (no manifest.json)",
            spec.image.display()
        ));
    } else {
        (ImageSource::Path(spec.image.clone()), None)
    };
    let mut medium = match src {
        ImageSource::Path(p) => {
            Medium::open(&p, kind).map_err(|e| format!("{}: {e}", p.display()))?
        }
        ImageSource::Plain2048(p) => {
            let len = std::fs::metadata(&p)
                .map_err(|e| format!("{}: {e}", p.display()))?
                .len();
            let file = ImageFile::binary("image", p.clone(), len);
            let layout =
                iso::layout(file, &mut notes).map_err(|e| format!("{}: {e}", p.display()))?;
            let source = FileSource::open(layout).map_err(|e| format!("{}: {e}", p.display()))?;
            Medium::new(Box::new(source), kind, p.display().to_string())
                .map_err(|e| format!("{}: {e}", p.display()))?
        }
    };
    notes.extend(medium.notes().iter().cloned());
    let replay = match (&spec.replay, project_map) {
        (Some(r), _) => Some(r.clone()),
        (None, Some(m)) if !spec.no_replay => Some(m),
        _ => None,
    };
    if let Some(r) = replay {
        let rp = Replay::open(&r, medium.layout(), spec.sample_choice()?)
            .map_err(|e| format!("replay {}: {e}", r.display()))?;
        medium
            .set_replay(rp)
            .map_err(|e| format!("replay {}: {e}", r.display()))?;
    }
    if let Some(cpst) = spec.dvd_cpst()? {
        medium
            .set_dvd_copyright(cpst, 0)
            .map_err(|e| format!("--dvd-copyright: {e}"))?;
    }
    let replay = medium.replay().map(Replay::summary);
    Ok(Loaded {
        medium,
        replay,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_checks() {
        let dir = std::env::temp_dir().join(format!("ds-vhba-spec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("a.iso");
        std::fs::write(&iso, vec![0u8; 16 * 2048]).unwrap();
        let s = DriveSpec::new(&iso).normalised().unwrap();
        assert!(s.image.is_absolute());
        assert_eq!(s.vendor, "DRVSALV");
        let bad = |f: &dyn Fn(&mut DriveSpec)| {
            let mut s = DriveSpec::new(&iso);
            f(&mut s);
            s.normalised().unwrap_err()
        };
        assert!(bad(&|s| s.vendor = "TOO LONG NAME".into()).contains("vendor"));
        assert!(bad(&|s| s.vendor = String::new()).contains("vendor"));
        assert!(bad(&|s| s.media = Some("floppy".into())).contains("--media"));
        assert!(bad(&|s| s.sample = Some("x".into())).contains("--sample"));
        assert!(bad(&|s| s.serial = Some("a b".into())).contains("serial"));
        assert!(bad(&|s| s.image = dir.join("missing.iso")).contains("missing"));
        let l = open(&s).unwrap();
        assert_eq!(l.medium.capacity(), 16);
        assert!(l.replay.is_none());
        // A plain directory is refused.
        assert!(open(&DriveSpec::new(&dir))
            .unwrap_err()
            .contains("not a .dsr"));
        assert_eq!(s.config(3).serial, "DSVD0003");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn recorder_spec_checks() {
        let dir = std::env::temp_dir().join(format!("ds-vhba-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = DriveSpec::recorder("DVD+R", Some(dir.join("out")))
            .normalised()
            .unwrap();
        assert_eq!(s.recorder_media().unwrap(), Some(BlankMedia::DvdPlusR));
        assert!(s.save.as_ref().unwrap().is_absolute());
        assert_eq!(
            DriveSpec::recorder("cd-r", None).normalised().unwrap().save,
            None
        );
        let e = DriveSpec::recorder("floppy", None)
            .normalised()
            .unwrap_err();
        assert!(e.contains("bd-re"), "{e}");
        let mut r = DriveSpec::recorder("cd-r", None);
        r.replay = Some(dir.join("x.map"));
        assert!(r.normalised().unwrap_err().contains("--replay"));
        let missing = DriveSpec::recorder("cd-r", Some(dir.join("no/such/dir/out")));
        assert!(missing.normalised().is_err());
        let mut img = DriveSpec::new(&dir);
        img.save = Some(dir.join("out"));
        assert!(img.normalised().unwrap_err().contains("--recorder"));
        // Older state files (no recorder fields) still load.
        let old: DriveSpec =
            serde_json::from_str(r#"{"image":"/x.iso","vendor":"DSTEST"}"#).unwrap();
        assert_eq!((old.recorder, old.save), (None, None));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn crc_matches_the_catalogue() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
