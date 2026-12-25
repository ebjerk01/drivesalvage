// SPDX-License-Identifier: GPL-3.0-or-later
//! Encrypted volumes in a rescued disk image (LUKS1/LUKS2, BitLocker,
//! VeraCrypt/TrueCrypt), opened read-only with the key the user types or
//! picks, then listed and copied from like any other volume. Never guesses:
//! one key, tried once against each key slot or protector the volume lists.
//! Keys are held only in zeroizing buffers ([`Key`]) and never reach the
//! work log, job index or any message.
//!
//! Provenance: original code over the CLI library's `unlock` and `disk`
//! modules.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage::disk::{self, Progress, Select};
use drivesalvage::salvage::ProgressMode;
use drivesalvage::unlock::{self as cli, Exported, KeyArgs, UnlockedImage};
pub use drivesalvage_unlock::{Info, Key, Options, Scheme};
use serde_json::json;

use crate::diskfiles::{self, Scanned};
use crate::{human, jobs, Result, Update};

/// An encrypted volume with a header (VeraCrypt and TrueCrypt volumes have
/// none: they look like random data and are only found with the key).
#[derive(Debug, Clone)]
pub struct Encrypted {
    /// Where it starts in the image.
    pub offset: u64,
    /// Its partition number, when it is a partition.
    pub partition: Option<u32>,
    /// What it is (no secrets).
    pub info: Info,
    /// "BitLocker, partition 2 (48.0 GB)".
    pub title: String,
    /// Cipher, key protectors and the state of each header copy, for people.
    pub lines: Vec<String>,
    /// What to ask the user for.
    pub ask: &'static str,
}

impl Encrypted {
    /// Which volume [`open`] unlocks.
    pub fn select(&self) -> Select {
        match self.partition {
            Some(n) => Select::Partition(n),
            None => Select::Offset(self.offset),
        }
    }
}

/// What to ask for to open a volume of `scheme`.
pub fn ask_for(scheme: Scheme) -> &'static str {
    match scheme {
        Scheme::BitLocker => {
            "the 48-digit recovery password, the user password, or the .BEK startup key file \
             (a saved recovery key text file works too)"
        }
        Scheme::Luks1 | Scheme::Luks2 => "the passphrase or the key file",
        Scheme::VeraCrypt | Scheme::TrueCrypt => {
            "the password (and the PIM if one was set when the volume was made)"
        }
    }
}

/// The encrypted volumes with a header in `image` (with `map`, else one
/// found next to it). Reads no key.
pub fn find(image: &Path, map: Option<&Path>) -> Result<Vec<Encrypted>> {
    let mut o = disk::open(image, map, true)?;
    let found = cli::info(&mut o, Select::All)?;
    Ok(found
        .into_iter()
        .map(|f| {
            let i = &f.info;
            let place = match f.partition {
                Some(n) => format!("partition {n}"),
                None => format!("at byte {}", f.offset),
            };
            let size = i
                .data_size
                .map(|s| format!(" ({})", human::bytes(s)))
                .unwrap_or_default();
            let mut lines = Vec::new();
            if let Some(c) = &i.cipher {
                lines.push(match i.key_bits {
                    Some(b) => format!("Cipher: {c}, {b}-bit key"),
                    None => format!("Cipher: {c}"),
                });
            }
            for s in &i.keyslots {
                lines.push(format!("Key {} ({}): {}", s.id, s.kind, s.state));
            }
            for h in &i.headers {
                lines.push(if h.ok() {
                    format!("{}: readable", h.name)
                } else {
                    format!("{}: {}", h.name, h.state)
                });
            }
            lines.extend(i.notes.iter().cloned());
            Encrypted {
                offset: f.offset,
                partition: f.partition,
                title: format!("{}, {place}{size}", i.scheme.name()),
                ask: ask_for(i.scheme),
                lines,
                info: f.info,
            }
        })
        .collect())
}

/// A typed password (or BitLocker recovery password). The bytes are taken
/// over and zeroed when the key is dropped.
pub fn password(bytes: Vec<u8>) -> Key {
    Key::password(bytes)
}

/// A key file the user picked (LUKS key file, BitLocker .BEK file or
/// recovery key text file), read once (at most 8 MiB).
pub fn key_file(path: &Path) -> Result<Key> {
    let k = KeyArgs {
        key_file: Some(path.to_owned()),
        ..KeyArgs::default()
    };
    cli::read_key(&k, "")
}

/// Unlock the volume `select` picks in `image` with `key`: a decrypted,
/// read-only view in which the image's unreadable sectors stay unreadable.
pub fn open(
    image: &Path,
    map: Option<&Path>,
    select: Select,
    key: &Key,
    opts: &Options,
) -> Result<UnlockedImage> {
    let o = disk::open(image, map, true)?;
    cli::open_volume(o, select, key, opts)
}

/// List the files of an unlocked volume (deleted ones included), like
/// [`diskfiles::scan`] does for a plain image.
pub fn scan(
    u: &mut UnlockedImage,
    image: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Scanned> {
    let folder = jobs::state_job_folder("files")?;
    let label = image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let what = u.unlocked.clone();
    jobs::run(
        "files",
        &label,
        &folder,
        // Where the key came from is not recorded; the key never is.
        json!({"image": image, "map": u.opened.map, "unlocked": what}),
        stop,
        update,
        |c| {
            let mut argv = vec![
                "disk".to_string(),
                "files".into(),
                image.to_string_lossy().into_owned(),
                "--deleted".into(),
                "--unlock".into(),
            ];
            if let Some(m) = &u.opened.map {
                argv.extend(["--map".into(), m.to_string_lossy().into_owned()]);
            }
            let t = c.step("List the files of the unlocked volume", &argv)?;
            let (table, vols) = {
                let up = &mut *c.update;
                let stop = c.stop;
                disk::scan(
                    &mut u.opened,
                    false,
                    Select::All,
                    true,
                    &mut |p: Progress| {
                        if let Progress::Volume { index, total, .. } = p {
                            up(Update::Fraction(
                                Some(index.saturating_sub(1) as f64 / total.max(1) as f64),
                                format!("Reading volume {index} of {total}…"),
                            ));
                        }
                        !stop.load(Ordering::Relaxed)
                    },
                )?
            };
            c.end(
                "List the files of the unlocked volume",
                t,
                &json!({"volumes": vols.len()}),
            )?;
            let mut s = diskfiles::scanned(&u.opened, image, &table, vols, false);
            s.notes.insert(0, cli::describe(u));
            Ok(s)
        },
        |s| s.summary.clone(),
    )
}

/// Write the decrypted volume to `out` (a new file) plus `out.map`, so it
/// can be opened again without the key. Unreadable sectors are zero in the
/// image and bad in the map.
pub fn export(u: &mut UnlockedImage, out: &Path, stop: &AtomicBool) -> Result<Exported> {
    cli::export(
        u,
        out,
        false,
        ProgressMode::None,
        &|| stop.load(Ordering::Relaxed),
        &mut std::io::sink(),
    )
}

/// Where [`export`] puts the decrypted image by default: next to `image`.
pub fn default_export(image: &Path) -> PathBuf {
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "volume".into());
    image.with_file_name(format!("{stem}-decrypted.img"))
}

#[cfg(test)]
mod tests;
