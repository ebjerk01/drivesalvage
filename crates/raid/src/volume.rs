// SPDX-License-Identifier: GPL-3.0-or-later
//! A virtual volume: members plus how to put them together, saved as a small
//! text file (a *volume file*, `.dsvol`) that `disk parts/files/extract/info`
//! open like an image.
//!
//! ```text
//! # drivesalvage volume 1
//! member = disk0.img
//! member = /dev/sdc
//! member = disk2.img
//! raid = auto                      # md superblocks; or a layout:
//! # raid = raid5:ls:chunk=64k:offset=1m:order=0,1,-
//! lv = vg0/home                    # optional: an LVM LV inside
//! seqno = 41                       # optional: older LVM metadata copy
//! include-stale = no
//! ```
//!
//! Relative member paths are taken from the volume file's directory. A member
//! may be a block device; it is opened read-only. Image members use their
//! ddrescue mapfile (`IMAGE.map`) when one is beside them.
//!
//! Provenance: original code.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

use crate::geometry::LayoutSpec;
use crate::scan::{self, Scan, ScanOptions};
use crate::source::{FileSource, Shared};

/// First line of a volume file.
pub const MAGIC: &str = "# drivesalvage volume 1";

/// Largest volume file read.
const MAX_FILE: u64 = 1 << 20;

/// How the members form an array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RaidChoice {
    /// From md superblocks (`name` picks one array by name or UUID when the
    /// members hold several).
    Auto(Option<String>),
    /// By hand.
    Layout(LayoutSpec),
    /// No array: LVM directly on the members.
    None,
}

/// What to open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeSpec {
    /// Members, in order.
    pub members: Vec<PathBuf>,
    /// The array.
    pub raid: RaidChoice,
    /// An LVM logical volume, `VG/LV`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lv: Option<String>,
    /// LVM metadata sequence number to use instead of the newest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seqno: Option<u64>,
    /// Use stale md members.
    pub include_stale: bool,
    /// Block devices may be members (read directly, read-only).
    pub allow_devices: bool,
}

/// An opened volume.
pub struct Volume {
    /// The bytes.
    pub source: Shared,
    /// What it is, for headers: `md dstest1 (raid5 left-symmetric, 4 members, 1 missing)`.
    pub description: String,
    /// Observations.
    pub notes: Vec<String>,
}

/// Whether `path` is a volume file (by its first line).
pub fn is_volume_file(path: &Path) -> bool {
    let Ok(m) = std::fs::metadata(path) else {
        return false;
    };
    if !m.is_file() || m.len() > MAX_FILE {
        return false;
    }
    use std::io::Read;
    let mut head = [0u8; 64];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    head[..n].starts_with(MAGIC.as_bytes())
}

/// Reads a volume file.
pub fn read_file(path: &Path) -> Result<VolumeSpec, String> {
    let m = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !m.is_file() || m.len() > MAX_FILE {
        return Err(format!("{} is not a volume file", path.display()));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    parse(&text, dir).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parses volume file text; relative members are taken from `dir`.
pub fn parse(text: &str, dir: &Path) -> Result<VolumeSpec, String> {
    if !text.starts_with(MAGIC) {
        return Err(format!("the first line is not '{MAGIC}'"));
    }
    let mut spec = VolumeSpec {
        members: Vec::new(),
        raid: RaidChoice::Auto(None),
        lv: None,
        seqno: None,
        include_stale: false,
        allow_devices: false,
    };
    for (no, line) in text.lines().enumerate().skip(1) {
        let line = line.split_once(" #").map_or(line, |(a, _)| a).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected 'key = value'", no + 1))?;
        let (k, v) = (k.trim(), v.trim());
        match k {
            "member" => {
                let p = PathBuf::from(v);
                spec.members
                    .push(if p.is_absolute() { p } else { dir.join(p) });
            }
            "raid" => {
                spec.raid = if v == "auto" {
                    RaidChoice::Auto(None)
                } else if let Some(n) = v.strip_prefix("auto ") {
                    RaidChoice::Auto(Some(n.trim().to_string()))
                } else if v == "none" {
                    RaidChoice::None
                } else {
                    RaidChoice::Layout(
                        LayoutSpec::parse(v).map_err(|e| format!("line {}: {e}", no + 1))?,
                    )
                }
            }
            "lv" => spec.lv = Some(v.to_string()),
            "seqno" => {
                spec.seqno = Some(
                    v.parse()
                        .map_err(|_| format!("line {}: seqno '{v}' is not a number", no + 1))?,
                )
            }
            "include-stale" => spec.include_stale = matches!(v, "yes" | "true" | "1"),
            "allow-devices" => spec.allow_devices = matches!(v, "yes" | "true" | "1"),
            _ => return Err(format!("line {}: unknown key '{k}'", no + 1)),
        }
    }
    if spec.members.is_empty() {
        return Err("no member lines".into());
    }
    if spec.members.len() > 256 {
        return Err("more than 256 members".into());
    }
    Ok(spec)
}

/// The volume file text for `spec` (member paths as given).
pub fn render(spec: &VolumeSpec) -> String {
    let mut s = format!("{MAGIC}\n# Open with: drivesalvage disk parts|files|extract THIS-FILE\n");
    for m in &spec.members {
        s.push_str(&format!("member = {}\n", m.display()));
    }
    match &spec.raid {
        RaidChoice::Auto(None) => s.push_str("raid = auto\n"),
        RaidChoice::Auto(Some(n)) => s.push_str(&format!("raid = auto {n}\n")),
        RaidChoice::Layout(l) => s.push_str(&format!("raid = {l}\n")),
        RaidChoice::None => s.push_str("raid = none\n"),
    }
    if let Some(l) = &spec.lv {
        s.push_str(&format!("lv = {l}\n"));
    }
    if let Some(q) = spec.seqno {
        s.push_str(&format!("seqno = {q}\n"));
    }
    if spec.include_stale {
        s.push_str("include-stale = yes\n");
    }
    if spec.allow_devices {
        s.push_str("allow-devices = yes\n");
    }
    s
}

/// Writes a volume file (new, or replacing only with `force`).
pub fn write_file(path: &Path, spec: &VolumeSpec, force: bool) -> Result<(), String> {
    if spec.members.iter().any(|m| m == path) {
        return Err(format!("{} is a member", path.display()));
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    if force {
        if path.exists() && !is_volume_file(path) {
            return Err(format!(
                "{} exists and is not a volume file; not replaced",
                path.display()
            ));
        }
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    let mut f = o.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("{} exists (use --force to replace it)", path.display())
        } else {
            format!("cannot create {}: {e}", path.display())
        }
    })?;
    f.write_all(render(spec).as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The error for a member that cannot be opened; a refused one gets a hint,
/// since a volume file whose members are disks needs root to read (seen with
/// an LVM volume on a real SSD, docs/HWTEST.md).
fn member_open_error(p: &std::path::Path, e: &std::io::Error) -> String {
    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
        " (members that are disks are read directly, which needs root: run it with sudo)"
    } else {
        ""
    };
    format!("cannot open member {}: {e}{hint}", p.display())
}

/// Opens members read-only. A block device is refused unless
/// `allow_devices` (image a failing disk first).
pub fn open_members(
    paths: &[PathBuf],
    allow_devices: bool,
) -> Result<Vec<(String, Shared)>, String> {
    paths
        .iter()
        .map(|p| {
            let s = FileSource::open(p, None, true).map_err(|e| member_open_error(p, &e))?;
            if s.is_device() && !allow_devices {
                return Err(format!(
                    "member {} is a block device: pass --allow-device-members to read it \
                     directly (read-only), or image it first (drivesalvage image) and give the image",
                    p.display()
                ));
            }
            Ok((p.display().to_string(), Arc::new(s) as Shared))
        })
        .collect()
}

fn describe_array(name: &str, a: &crate::array::Array) -> String {
    let st = a.state();
    let mut s = format!(
        "{name} ({}, {} member{}",
        a.geometry().level.describe(),
        st.slots,
        if st.slots == 1 { "" } else { "s" }
    );
    if !st.missing.is_empty() {
        s.push_str(&format!(", {} missing", st.missing.len()));
    }
    s.push(')');
    s
}

/// Opens the volume `spec` describes.
pub fn open(spec: &VolumeSpec) -> Result<Volume, String> {
    let inputs = open_members(&spec.members, spec.allow_devices)?;
    open_inputs(spec, &inputs)
}

/// Opens the volume `spec` describes over already opened members.
pub fn open_inputs(spec: &VolumeSpec, inputs: &[(String, Shared)]) -> Result<Volume, String> {
    let opts = ScanOptions {
        include_stale: spec.include_stale,
        seqno: spec.seqno,
        history: false,
    };
    let mut notes = Vec::new();
    // The array, if any.
    let (base, base_desc): (Option<Shared>, String) = match &spec.raid {
        RaidChoice::Layout(l) => {
            let srcs: Vec<Shared> = inputs.iter().map(|(_, s)| s.clone()).collect();
            let a = scan::assemble_spec(&srcs, l)?;
            notes.extend(a.notes().iter().cloned());
            let d = describe_array("array", &a);
            (Some(Arc::new(a) as Shared), d)
        }
        RaidChoice::None => (None, String::new()),
        RaidChoice::Auto(pick) => {
            let sc: Scan = scan::scan(inputs, opts);
            let mut arrays: Vec<_> = sc
                .md
                .iter()
                .filter(|(set, _)| {
                    pick.as_ref().is_none_or(|p| {
                        &set.name == p || &set.uuid == p || set.name.ends_with(&format!(":{p}"))
                    })
                })
                .collect();
            if spec.lv.is_some() && arrays.len() != 1 {
                // LVM may sit on the members or on any array: let the LV
                // lookup below search everything the scan found.
                return open_lv(spec, &sc, notes);
            }
            match arrays.len() {
                0 => {
                    if spec.lv.is_some() {
                        return open_lv(spec, &sc, notes);
                    }
                    return Err(
                        "no md superblocks on the members; give a layout (raid assemble \
                         --layout, or see raid guess) or an LVM LV"
                            .into(),
                    );
                }
                1 => {}
                _ => {
                    return Err(format!(
                        "the members hold {} md arrays ({}); pick one with --array NAME",
                        arrays.len(),
                        arrays
                            .iter()
                            .map(|(s, _)| if s.name.is_empty() {
                                s.uuid.clone()
                            } else {
                                s.name.clone()
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                }
            }
            let (set, a) = arrays.remove(0);
            let Some(a) = a else {
                return Err(format!(
                    "md array {} cannot be assembled: {}",
                    set.uuid,
                    set.error.clone().unwrap_or_default()
                ));
            };
            if spec.lv.is_some() {
                return open_lv(spec, &sc, notes);
            }
            notes.extend(set.notes.iter().cloned());
            for (l, e) in &set.stale {
                notes.push(format!("stale member left out: {l} (events {e})"));
            }
            let name = if set.name.is_empty() {
                format!("md {}", set.uuid)
            } else {
                format!("md {}", set.name)
            };
            let d = describe_array(&name, a);
            (Some(a.clone() as Shared), d)
        }
    };
    if spec.lv.is_some() {
        let mut inputs2: Vec<(String, Shared)> = inputs.to_vec();
        if let Some(b) = base {
            inputs2 = vec![(base_desc.clone(), b)];
        }
        let sc = scan::scan(&inputs2, opts);
        return open_lv(spec, &sc, notes);
    }
    match base {
        Some(b) => Ok(Volume {
            source: b,
            description: base_desc,
            notes,
        }),
        None => Err("nothing to open: give a layout, raid = auto, or an LV".into()),
    }
}

fn open_lv(spec: &VolumeSpec, sc: &Scan, mut notes: Vec<String>) -> Result<Volume, String> {
    let want = spec.lv.as_deref().unwrap_or("");
    let (vg_name, lv_name) = want
        .split_once('/')
        .ok_or_else(|| format!("LV '{want}' is not VG/LV"))?;
    let set = sc
        .vgs
        .iter()
        .find(|s| s.vg.name == vg_name)
        .ok_or_else(|| {
            let have: Vec<String> = sc.vgs.iter().map(|s| s.vg.name.clone()).collect();
            if have.is_empty() {
                format!("no LVM volume group found (looking for {vg_name})")
            } else {
                format!("no volume group '{vg_name}' (found: {})", have.join(", "))
            }
        })?;
    if spec.seqno.is_some_and(|q| q != set.vg.seqno) {
        return Err(format!(
            "volume group {vg_name} has no metadata copy with seqno {}",
            spec.seqno.unwrap_or(0)
        ));
    }
    for m in &set.missing {
        notes.push(format!(
            "PV {m} of {vg_name} is missing: its extents read as zeros and are listed as damaged"
        ));
    }
    let lv = set.open_lv(lv_name)?;
    Ok(Volume {
        description: format!("LV {vg_name}/{lv_name} (metadata seqno {})", set.vg.seqno),
        source: Arc::new(lv),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_member_gets_the_root_hint() {
        let p = Path::new("/dev/sdz");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let m = member_open_error(p, &denied);
        assert!(m.contains("/dev/sdz") && m.contains("needs root"), "{m}");
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!member_open_error(p, &missing).contains("root"));
    }

    #[test]
    fn file_round_trip() {
        let spec = VolumeSpec {
            members: vec![PathBuf::from("/x/a.img"), PathBuf::from("/dev/sdz")],
            raid: RaidChoice::Layout(LayoutSpec::parse("raid5:ls:chunk=64k:order=1,0,-").unwrap()),
            lv: Some("vg/lv".into()),
            seqno: Some(4),
            include_stale: true,
            allow_devices: true,
        };
        let t = render(&spec);
        assert_eq!(parse(&t, Path::new("/")).unwrap(), spec);
        let rel = parse(&format!("{MAGIC}\nmember = a.img\n"), Path::new("/d")).unwrap();
        assert_eq!(rel.members, vec![PathBuf::from("/d/a.img")]);
        assert!(parse("member = a", Path::new("/")).is_err());
        assert!(parse(&format!("{MAGIC}\nbogus = 1\nmember = a\n"), Path::new("/")).is_err());
    }
}
