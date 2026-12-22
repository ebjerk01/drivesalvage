// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared test helpers. Tests use temporary files only, never devices.
//!
//! Provenance: our own test helpers.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// The hand-written sample mapfile, in canonical layout.
pub const SAMPLE: &str = include_str!("../fixtures/sample_map.txt");

/// A fresh directory under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "drivesalvage-image-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Text of a synthetic mapfile with `n` blocks of 4 KiB, cycling through statuses.
pub fn synthetic_map(n: usize) -> String {
    let statuses = ['+', '?', '+', '*', '+', '/', '+', '-'];
    let mut s = String::from("# synthetic\n0x0 ? 1\n");
    for i in 0..n {
        s.push_str(&format!(
            "{:#x} 4096 {}\n",
            i * 4096,
            statuses[i % statuses.len()]
        ));
    }
    s
}
