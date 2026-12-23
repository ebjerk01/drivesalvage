// SPDX-License-Identifier: GPL-3.0-or-later
//! Validates every entry of the community database (`db/`), both as compiled
//! into the binary and as read from the source tree.
//!
//! Provenance: original code.

use std::path::PathBuf;

use drivesalvage_diag::db::Db;

fn db_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../db")
}

#[test]
fn builtin_database_parses_and_validates() {
    let (db, errors) = Db::from_sources(Db::builtin_files().iter().copied());
    assert!(errors.is_empty(), "parse errors: {errors:#?}");
    let errors = db.validate();
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
    assert!(!db.is_empty());
    assert_eq!(db.len(), Db::builtin().len());
}

#[test]
fn every_entry_cites_sources_and_seed_entries_are_marked() {
    let db = Db::builtin();
    for e in db.entries() {
        assert!(!e.sources.is_empty(), "{} {} has no sources", e.kind, e.id);
        // An entry not marked as seed data was checked on a drive we own and
        // says so in an observation source (docs/DB.md, rule 3).
        assert!(
            e.seed
                || e.sources
                    .iter()
                    .any(|s| s.kind == drivesalvage_diag::db::SourceKind::Observation),
            "{} {} is neither seed data nor observed",
            e.kind,
            e.id
        );
        for s in e.sources {
            // http only where the source has no working https (the
            // AccurateRip list, the USB ID repository); our own observations
            // cite the repository's documentation.
            assert!(
                s.url.starts_with("https://")
                    || s.url.starts_with("http://www.accuraterip.com/")
                    || s.url.starts_with("http://www.linux-usb.org/")
                    || (s.kind == drivesalvage_diag::db::SourceKind::Observation
                        && s.url.starts_with("docs/")),
                "{} {}: {}",
                e.kind,
                e.id,
                s.url
            );
        }
    }
}

#[test]
fn every_file_compiled_in_matches_the_tree() {
    let (tree, errors) = Db::from_dir(&db_dir()).expect("read db/");
    assert!(errors.is_empty(), "{errors:#?}");
    assert!(tree.validate().is_empty());
    assert_eq!(tree.len(), Db::builtin().len(), "rebuild: db/ changed");
    let mut built: Vec<&str> = Db::builtin_files().iter().map(|(p, _)| *p).collect();
    built.sort_unstable();
    let mut files: Vec<&str> = tree.files.iter().map(String::as_str).collect();
    files.sort_unstable();
    assert_eq!(built, files);
}

#[test]
fn the_repository_stores_hashes_only() {
    // Only text below db/: no firmware or disc images.
    fn walk(d: &std::path::Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut all = Vec::new();
    walk(&db_dir(), &mut all);
    for p in all {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        assert!(
            matches!(ext, "yaml" | "yml" | "md"),
            "unexpected file in db/: {}",
            p.display()
        );
        let bytes = std::fs::read(&p).unwrap();
        assert!(
            std::str::from_utf8(&bytes).is_ok(),
            "{} is not text",
            p.display()
        );
        assert!(bytes.len() < 256 * 1024, "{} is too large", p.display());
    }
    for f in &Db::builtin().firmware {
        assert_eq!(f.sha256.len(), 64);
    }
}
