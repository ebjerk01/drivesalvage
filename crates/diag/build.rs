// SPDX-License-Identifier: GPL-3.0-or-later
//! Compiles the community database (`db/` at the workspace root) into the
//! binary: every `*.yaml` file below `db/` becomes an `include_str!` entry, so
//! the tool works offline and adding a file needs no code change.
//!
//! Provenance: original code (a build script that embeds our own database
//! files).

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|e| e == "yaml" || e == "yml") {
            out.push(p);
        }
    }
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let db = manifest.join("../../db");
    println!("cargo:rerun-if-changed={}", db.display());
    let mut files = Vec::new();
    collect(&db, &mut files);
    let mut src = String::from("/// The database files compiled in: (path below db/, contents).\n");
    src.push_str("pub const FILES: &[(&str, &str)] = &[\n");
    for f in &files {
        println!("cargo:rerun-if-changed={}", f.display());
        let rel = f
            .strip_prefix(&db)
            .unwrap_or(f)
            .to_string_lossy()
            .replace('\\', "/");
        let abs = fs::canonicalize(f).unwrap_or_else(|_| f.clone());
        let _ = writeln!(
            src,
            "    ({rel:?}, include_str!({:?})),",
            abs.display().to_string()
        );
    }
    src.push_str("];\n");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("db_files.rs");
    fs::write(out, src).expect("write db_files.rs");
}
