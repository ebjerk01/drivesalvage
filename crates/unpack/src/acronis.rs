// SPDX-License-Identifier: GPL-3.0-or-later
//! Acronis True Image `.tib` file-level backups as an archive: the members
//! of one backup version, read by `drivesalvage-acronis` (see its `tib`
//! module and docs/ACRONIS.md for the format and how it was learned).
//!
//! Members are `DRIVE/PATH` (`N/docs/a.txt`, the drive root `N`). Every
//! data block is checked (zlib's Adler-32 and the block's MD5 in the index);
//! a block that fails is a damaged range of its file, never filled in.
//!
//! Provenance: original code over `drivesalvage-acronis` (see its provenance notes and docs/ACRONIS.md).

use std::io::Read;
use std::path::Path;

use drivesalvage_acronis::tib::{self, EntryKind};

use crate::{Error, Kind, Member, Options, Progress, Report, Sink, Status};

/// Whether `path` is a `.tib` volume of the 2015+ format (by content).
pub fn is_tib(path: &Path) -> bool {
    let mut h = [0u8; 32];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut h))
        .is_ok()
        && tib::is_header(&h)
}

/// `N:/docs/a.txt` -> `N/docs/a.txt`.
fn member_path(p: &str) -> String {
    match p.split_once(':') {
        Some((d, rest)) if d.len() == 1 => format!("{d}{rest}"),
        _ => p.to_string(),
    }
    .trim_end_matches('/')
    .to_string()
}

/// Read the backup `path` belongs to (version `opts.tib_version`, else the
/// newest).
pub fn read(
    path: &Path,
    opts: &Options,
    sink: &mut dyn Sink,
    report: &mut Report,
) -> Result<(), Error> {
    let a = tib::Archive::open(path).map_err(|e| Error(e.to_string()))?;
    let (entries, notes) = a
        .entries(opts.tib_version)
        .map_err(|e| Error(e.to_string()))?;
    let ver = opts
        .tib_version
        .unwrap_or_else(|| a.slices.last().map(|s| s.number).unwrap_or(1));
    report.input = path.display().to_string();
    report.format = "acronis-tib".into();
    report.variant = Some(format!(
        "version {ver} of {}",
        a.slices.iter().map(|s| s.number).max().unwrap_or(1)
    ));
    report.notes.extend(a.notes.iter().cloned());
    for s in &a.slices {
        if let Some(p) = &s.problem {
            report.notes.push(format!("version {}: {p}", s.number));
        }
        for m in &s.missing {
            report.notes.push(format!("missing: {m}"));
        }
    }
    report.notes.extend(notes);
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let mut done = 0u64;
    for e in &entries {
        if sink.cancelled() {
            report.complete = false;
            break;
        }
        if report.members.len() as u64 >= opts.limits.max_members {
            report.complete = false;
            report.notes.push(format!(
                "stopped at the {}-member limit",
                opts.limits.max_members
            ));
            break;
        }
        let kind = match e.kind {
            EntryKind::File => Kind::File,
            EntryKind::Dir | EntryKind::Root => Kind::Dir,
            EntryKind::Junction | EntryKind::Symlink => Kind::Symlink,
            EntryKind::Other(_) => Kind::Other,
        };
        let mut m = Member::new(member_path(&e.path), kind);
        m.size = if kind == Kind::File { e.size } else { 0 };
        m.mtime = (e.mtime_ms > 0).then_some((e.mtime_ms / 1000) as i64);
        m.link = e.link.clone();
        m.offset = e.meta;
        if e.path.starts_with("_unnamed/") {
            m.notes
                .push("name lost with the listing; found by scanning".into());
        }
        if !e.changed {
            m.notes.push("unchanged since an earlier version".into());
        }
        if kind == Kind::File {
            m.method = Some("zlib".into());
        }
        let want = sink.begin(&m);
        if kind == Kind::File {
            let mut sink_err = None;
            let r = a.read_file(e, &mut |off, d| {
                if want && sink_err.is_none() {
                    if let Err(x) = sink.data(off, d) {
                        sink_err = Some(x);
                    }
                }
                Ok(())
            });
            match r {
                Ok(r) => {
                    for &(s, t) in &r.damaged {
                        m.damage(s, t);
                    }
                    m.checksum_ok = Some(r.verified);
                    m.notes.extend(r.notes);
                }
                Err(x) => {
                    m.damage(0, m.size);
                    m.notes.push(x);
                }
            }
            if let Some(x) = sink_err {
                m.notes.push(format!("not written: {x}"));
            }
            done += e.size;
            sink.progress(Progress {
                done,
                total,
                members: report.members.len() as u64 + 1,
            });
        }
        m.settle();
        if m.status == Status::Intact && m.checksum_ok == Some(false) {
            m.status = Status::Damaged;
        }
        sink.end(&m);
        report.members.push(m);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_paths() {
        assert_eq!(member_path("N:/docs/a.txt"), "N/docs/a.txt");
        assert_eq!(member_path("N:"), "N");
        assert_eq!(member_path("_unnamed/at-5"), "_unnamed/at-5");
    }
}
