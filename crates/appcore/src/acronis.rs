// SPDX-License-Identifier: GPL-3.0-or-later
//! Acronis True Image backups for the desktop app (no page yet): what a
//! backup holds, a chosen disk or partition of a chosen version as an image
//! for the disk-files views, export to an image plus mapfile, and the files
//! of a `.tib` file backup. Passwords are the user's own, held in
//! zeroizing [`Key`]s and tried once; nothing is guessed.
//!
//! Provenance: original code over `drivesalvage-acronis` and the CLI
//! library's `acronis`, `disk` and `unpack` modules.

use std::fs::OpenOptions as FsOpen;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub use drivesalvage::acronis::Pick;
use drivesalvage::disk::Opened;
use drivesalvage_acronis::tib;
pub use drivesalvage_acronis::tibx::{Info, Target, VerifyReport};
pub use drivesalvage_acronis::{ErrorKind, Key, Kind};
use serde::Serialize;

use crate::Result;

/// Which kind of Acronis backup `path` is, by content.
pub fn detect(path: &Path) -> Option<Kind> {
    drivesalvage_acronis::detect(path)
}

/// A `.tib` file backup's versions.
#[derive(Debug, Clone, Serialize)]
pub struct FilesInfo {
    /// Versions (slices), oldest first.
    pub slices: Vec<tib::Slice>,
    /// Entries per version (`None`: unreadable).
    pub entries: Vec<Option<usize>>,
    /// Notes (missing slices and the like).
    pub notes: Vec<String>,
}

/// What a backup holds.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Backup {
    /// A `.tibx` disk or partition image.
    Image(Info),
    /// A `.tib` file backup.
    Files(FilesInfo),
}

/// The error text for people; `NeedPassword` and `WrongPassword` are worth
/// asking again for.
pub fn describe_error(e: &drivesalvage_acronis::Error) -> String {
    e.msg.clone()
}

/// What the backup at `path` holds. An encrypted `.tibx` without `key` is
/// listed with its versions only (`Info::locked`).
pub fn open(
    path: &Path,
    key: Option<&Key>,
    next: &[PathBuf],
) -> std::result::Result<Backup, drivesalvage_acronis::Error> {
    match detect(path) {
        Some(Kind::Tibx) => {
            let a = drivesalvage_acronis::tibx::Archive::open(
                path,
                &drivesalvage_acronis::tibx::OpenOptions {
                    key,
                    extra: next.to_vec(),
                },
            )?;
            Ok(Backup::Image(a.info().clone()))
        }
        Some(Kind::Tib) => {
            let a = tib::Archive::open(path)?;
            let entries = a
                .slices
                .iter()
                .map(|s| a.entries(Some(s.number)).map(|(e, _)| e.len()).ok())
                .collect();
            Ok(Backup::Files(FilesInfo {
                slices: a.slices.clone(),
                entries,
                notes: a.notes.clone(),
            }))
        }
        None => Err(drivesalvage_acronis::Error::new(
            ErrorKind::NotAcronis,
            format!("{}: not an Acronis backup", path.display()),
        )),
    }
}

/// A disk or partition of a `.tibx` version as an image the disk-files
/// views read (every page of its chunks checked first, so files touching
/// damaged chunks are rated damaged).
pub fn open_image(path: &Path, pick: &Pick, key: Option<&Key>) -> Result<Opened> {
    drivesalvage::acronis::open_disk(path, None, pick, key, true)
}

/// Check a `.tibx` throughout (pages and chunk SHA-1s). `progress(done,
/// total)`; `cancel` stops it.
pub fn verify(
    path: &Path,
    key: Option<&Key>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<VerifyReport> {
    let a = drivesalvage_acronis::tibx::Archive::open(
        path,
        &drivesalvage_acronis::tibx::OpenOptions {
            key,
            extra: Vec::new(),
        },
    )
    .map_err(|e| e.msg)?;
    a.verify(&mut |d, t| {
        progress(d, t);
        !cancel.load(Ordering::Relaxed)
    })
    .map_err(|e| e.msg)
}

/// What [`export`] wrote.
#[derive(Debug, Clone, Serialize)]
pub struct Exported {
    /// The view ("version 3, disk1").
    pub view: String,
    /// The image.
    pub output: PathBuf,
    /// Its mapfile (`OUT.map`).
    pub mapfile: PathBuf,
    /// Bytes written.
    pub bytes: u64,
    /// Bytes of damaged or missing chunks (zeros in the image, bad in the
    /// map).
    pub unreadable_bytes: u64,
    /// Stopped before the end.
    pub cancelled: bool,
    /// Notes on the view.
    pub notes: Vec<String>,
}

/// Write a disk or partition of a `.tibx` version to `out` (created new)
/// plus `out.map`.
pub fn export(
    path: &Path,
    pick: &Pick,
    key: Option<&Key>,
    out: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Exported> {
    let a = drivesalvage_acronis::tibx::Archive::open(
        path,
        &drivesalvage_acronis::tibx::OpenOptions {
            key,
            extra: Vec::new(),
        },
    )
    .map_err(|e| e.msg)?;
    let mut v = a.view(pick.version, pick.target()).map_err(|e| e.msg)?;
    let mut mp = out.as_os_str().to_owned();
    mp.push(".map");
    let map_path = PathBuf::from(mp);
    let create = |p: &Path| {
        FsOpen::new()
            .write(true)
            .create_new(true)
            .open(p)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    format!("{} exists", p.display())
                } else {
                    format!("cannot create {}: {e}", p.display())
                }
            })
    };
    if map_path.exists() {
        return Err(format!("{} exists", map_path.display()));
    }
    let mut f = create(out)?;
    let size = v.size();
    let mut stopped = false;
    let (done, bad) = {
        let mut w = io::BufWriter::with_capacity(4 << 20, &mut f);
        let r = v
            .copy_to(&mut w, &mut |d, t| {
                progress(d, t);
                stopped = cancel.load(Ordering::Relaxed);
                !stopped
            })
            .and_then(|x| w.flush().map(|()| x));
        r.map_err(|e| format!("cannot write {}: {e}", out.display()))?
    };
    f.sync_all()
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    let map = drivesalvage::unlock::mapfile_for(&bad, done, size);
    let mut m = create(&map_path)?;
    m.write_all(map.as_bytes())
        .and_then(|()| m.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", map_path.display()))?;
    Ok(Exported {
        view: v.label.clone(),
        output: out.to_path_buf(),
        mapfile: map_path,
        bytes: done,
        unreadable_bytes: bad.total_below(done),
        cancelled: stopped,
        notes: v.notes.clone(),
    })
}

/// The files of a `.tib` file backup's version (`None`: the newest), each
/// rated intact or damaged (every block checksum is read).
pub fn tib_files(path: &Path, version: Option<u32>) -> Result<drivesalvage_unpack::Report> {
    let opts = drivesalvage_unpack::Options {
        tib_version: version,
        ..Default::default()
    };
    drivesalvage_unpack::read_path(path, None, &opts, &mut drivesalvage_unpack::NullSink)
        .map_err(|e| e.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_acronis::testkit::{self, Layout, Tb, Tx};

    fn dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ds-appcore-acronis-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn image_backup_open_and_export() {
        let d = dir("tibx");
        let mut tx = Tx::new(None);
        tx.version(1, 1, 1_798_150_000_000);
        let data = testkit::pattern(64 * 1024, 4);
        tx.disk(1, 4096, &[0u8; 512], &[(1, 2048, &data, 7)], 16 * 1024);
        let p = tx.write(&d, "B", &Layout::default()).remove(0);
        assert_eq!(detect(&p), Some(Kind::Tibx));
        let Backup::Image(i) = open(&p, None, &[]).unwrap() else {
            panic!("not an image backup");
        };
        assert_eq!(i.versions.len(), 1);
        let pick = Pick {
            part: Some(1),
            ..Pick::default()
        };
        let o = open_image(&p, &pick, None).unwrap();
        assert_eq!(o.size, data.len() as u64);
        let out = d.join("p.img");
        let x = export(
            &p,
            &pick,
            None,
            &out,
            &AtomicBool::new(false),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(x.unreadable_bytes, 0);
        assert_eq!(std::fs::read(&out).unwrap(), data);
        assert!(export(
            &p,
            &pick,
            None,
            &out,
            &AtomicBool::new(false),
            &mut |_, _| {}
        )
        .is_err());
        let r = verify(&p, None, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
        assert!(r.ok);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn file_backup_listing() {
        let d = dir("tib");
        let mut tb = Tb::default();
        let p = tb.slice(
            &d,
            "F",
            1,
            &[testkit::file("N:/a.txt", b"abc".to_vec())],
            &[],
        );
        assert_eq!(detect(&p), Some(Kind::Tib));
        let Backup::Files(f) = open(&p, None, &[]).unwrap() else {
            panic!("not a file backup");
        };
        assert_eq!(f.entries, vec![Some(1)]);
        let r = tib_files(&p, None).unwrap();
        assert_eq!(r.members[0].path, "N/a.txt");
        assert_eq!(r.summary.intact, 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
