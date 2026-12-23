// SPDX-License-Identifier: GPL-3.0-or-later
//! Binding real drives: from the path the user chose to an opened SCSI generic
//! node and its identity.
//!
//! - The path is checked lexically first (absolute, under `/dev/`, no `.` or
//!   `..`), then its symlinks are followed one component at a time, and
//!   only while every step stays inside `/dev` ([`resolve_node`]): the
//!   helper runs as root here, so it never looks anywhere else on behalf of
//!   the client, and every failure outside `/dev` gives the same message.
//! - Only `/dev/srN` and `/dev/sgN` are accepted (after resolving symlinks);
//!   an `srN` is mapped to its `sgN` through sysfs, so the helper opens
//!   nothing but `/dev/sg*` nodes, read-only and non-blocking.
//! - One drive is bound once: a second `--device` naming the same drive (its
//!   `srN` and its `sgN`, say) is refused ([`bind_all`]).
//! - The opened descriptor must be a character device of the SCSI generic
//!   major (21); its sysfs device (`/sys/dev/char/21:N` resolved, the parent
//!   of `scsi_generic/sgN`) gives the SCSI device path and peripheral type.
//! - The type must be an optical drive, and INQUIRY must report the same
//!   type and the `--model` the client named.
//! - Before every command the identity is observed again from the open
//!   descriptor: `fstat`, sysfs, INQUIRY and VPD page 80h.
//!
//! Provenance: Documentation/admin-guide/devices.txt (char major 21 = SCSI
//! generic), Documentation/admin-guide/sysfs-rules.rst (`/sys/dev/char`),
//! Linux `makedev(3)` encoding of device numbers. Original code.

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use drivesalvage_transport::helper::model_name;
use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};

use crate::args::DeviceArg;
use crate::identity::{check_type, inquire, same_drive, Identity};
use crate::server::Bound;

/// Character major of the SCSI generic driver.
pub const SG_MAJOR: u64 = 21;

/// Major number of a `dev_t` (glibc encoding).
pub fn dev_major(d: u64) -> u64 {
    ((d >> 8) & 0xfff) | ((d >> 32) & !0xfff)
}

/// Minor number of a `dev_t` (glibc encoding).
pub fn dev_minor(d: u64) -> u64 {
    (d & 0xff) | ((d >> 12) & !0xff)
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Symlinks followed at most, as the kernel's limit (path_resolution(7)).
const MAX_LINKS: usize = 40;

/// The one message for every path that does not lead to a node in `/dev`:
/// it does not say whether anything exists there.
fn not_in_dev(path: &Path) -> String {
    format!(
        "{}: not an optical drive node in /dev (give /dev/srN or its /dev/sgN)",
        path.display()
    )
}

/// The names under `root` of an absolute path, if it is lexically inside
/// `root` (no `.` or `..`).
fn components_under(root: &Path, p: &Path) -> Option<Vec<std::ffi::OsString>> {
    use std::os::unix::ffi::OsStrExt;
    // On the raw bytes: `components()` would quietly drop a `.`.
    if !p.is_absolute()
        || p.as_os_str()
            .as_bytes()
            .split(|&b| b == b'/')
            .any(|s| s == b"." || s == b"..")
    {
        return None;
    }
    let rest: Vec<_> = p
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|x| match x {
            Component::Normal(n) => Some(n.to_os_string()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!rest.is_empty()).then_some(rest)
}

/// Whether the helper may look inside the directory `m` describes (from
/// lstat): owned by root and writable by no one else, so only root can
/// change what is in it while the helper looks. `/dev` and `/dev/disk/...`
/// are; `/dev/shm` and `/dev/mqueue` (world-writable) are not.
pub fn trusted_dir(m: &fs::Metadata) -> bool {
    m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0
}

/// Follows the symlinks of `path` one name at a time inside `root`: only
/// through directories `trusted` accepts, and only while every link target
/// stays inside `root`. The result has no symlink in it.
fn walk(root: &Path, path: &Path, trusted: &dyn Fn(&fs::Metadata) -> bool) -> Option<PathBuf> {
    if path.as_os_str().len() > 4096 {
        return None;
    }
    let mut pending: std::collections::VecDeque<_> = components_under(root, path)?.into();
    if !trusted(&fs::symlink_metadata(root).ok()?) {
        return None;
    }
    let mut cur = root.to_path_buf();
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        let next = cur.join(&name);
        let meta = fs::symlink_metadata(&next).ok()?;
        if meta.file_type().is_symlink() {
            links += 1;
            if links > MAX_LINKS {
                return None;
            }
            let target = fs::read_link(&next).ok()?;
            let joined = join_lexically(&cur, &target)?;
            let mut names = components_under(root, &joined)?;
            names.extend(pending.drain(..));
            pending = names.into();
            cur = root.to_path_buf();
            continue;
        }
        // Descend only into a directory no one but root can change.
        if !pending.is_empty() && !trusted(&meta) {
            return None;
        }
        cur = next;
    }
    Some(cur)
}

/// A symlink target made absolute against `dir` and normalised lexically
/// (`.` dropped, `..` removes a name); `None` when it leaves the root.
fn join_lexically(dir: &Path, target: &Path) -> Option<PathBuf> {
    let mut out = if target.is_absolute() {
        PathBuf::from("/")
    } else {
        dir.to_path_buf()
    };
    for c in target.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(n) => out.push(n),
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Follows the symlinks of `path` one name at a time, looking only inside
/// `/dev`, only through root-owned directories no one else can write
/// ([`trusted_dir`]): a link whose target leaves `/dev` is not followed,
/// and `/dev/shm` is not entered. The result has no symlink in it. Every
/// failure is [`not_in_dev`].
pub fn resolve_in_dev(path: &Path) -> Result<PathBuf, String> {
    walk(Path::new("/dev"), path, &trusted_dir).ok_or_else(|| not_in_dev(path))
}

/// The `/dev/sgN` node for a chosen path (`/dev/srN`, `/dev/sgN` or a
/// symlink inside `/dev` to one, such as `/dev/cdrom`).
pub fn resolve_node(path: &Path) -> Result<PathBuf, String> {
    let real = resolve_in_dev(path)?;
    let name = real
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    if real.parent() != Some(Path::new("/dev")) {
        return Err(not_in_dev(path));
    }
    match classify(&name)? {
        Node::Generic => Ok(real),
        Node::Optical => sg_of_sr(path, &name),
    }
}

/// What a node name is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Node {
    /// `sgN`.
    Generic,
    /// `srN`.
    Optical,
}

/// Accepts `sgN` and `srN`; explains every other name.
pub fn classify(name: &str) -> Result<Node, String> {
    if numbered(name, "sg") {
        return Ok(Node::Generic);
    }
    if numbered(name, "sr") {
        return Ok(Node::Optical);
    }
    let disk = [
        "sd", "nvme", "vd", "hd", "xvd", "mmcblk", "loop", "dm-", "md", "zd", "nbd",
    ];
    if disk.iter().any(|p| name.starts_with(p)) {
        return Err(format!(
            "{name}: block disks are refused (drive-state commands apply to optical drives only)"
        ));
    }
    if name.starts_with("st") || name.starts_with("nst") {
        return Err(format!(
            "{name}: tape drives are not supported by the helper yet"
        ));
    }
    Err(format!(
        "{name}: not an optical drive node (give /dev/srN or its /dev/sgN)"
    ))
}

fn sg_of_sr(path: &Path, name: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(format!("/sys/class/block/{name}/device/scsi_generic"));
    let mut sg: Vec<String> = fs::read_dir(&dir)
        .map_err(|e| {
            format!(
                "{}: no SCSI generic node ({}: {e})",
                path.display(),
                dir.display()
            )
        })?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| numbered(n, "sg"))
        .collect();
    if sg.len() != 1 {
        return Err(format!(
            "{}: expected one SCSI generic node, found {}",
            path.display(),
            sg.len()
        ));
    }
    Ok(PathBuf::from(format!("/dev/{}", sg.remove(0))))
}

/// The SCSI device behind the sg node with device number `rdev`: its sysfs
/// path and peripheral type.
pub fn sysfs_of(rdev: u64) -> Result<(String, u8), String> {
    let (maj, min) = (dev_major(rdev), dev_minor(rdev));
    if maj != SG_MAJOR {
        return Err(format!(
            "device {maj}:{min} is not a SCSI generic node (major {SG_MAJOR})"
        ));
    }
    let class = fs::canonicalize(format!("/sys/dev/char/{maj}:{min}"))
        .map_err(|e| format!("sysfs for {maj}:{min}: {e}"))?;
    let parent = class
        .parent()
        .ok_or_else(|| format!("sysfs path {} has no parent", class.display()))?;
    if parent.file_name().and_then(|n| n.to_str()) != Some("scsi_generic") {
        return Err(format!(
            "sysfs path {} is not a SCSI generic class device",
            class.display()
        ));
    }
    let dev = parent
        .parent()
        .ok_or_else(|| format!("sysfs path {} has no SCSI device", class.display()))?;
    let t =
        fs::read_to_string(dev.join("type")).map_err(|e| format!("{}/type: {e}", dev.display()))?;
    let t: u8 = t
        .trim()
        .parse()
        .map_err(|_| format!("{}/type: {:?} is not a number", dev.display(), t.trim()))?;
    let s = dev
        .to_str()
        .ok_or_else(|| format!("sysfs path {} is not UTF-8", dev.display()))?;
    Ok((s.to_string(), t))
}

/// Observes the identity of the drive behind `dev` (opened at `node`).
pub fn observe(dev: &mut LinuxDevice, node: &str) -> Result<Identity, String> {
    let meta = dev.metadata().map_err(|e| format!("fstat {node}: {e}"))?;
    if !meta.file_type().is_char_device() {
        return Err(format!("{node} is not a character device"));
    }
    let (sysfs, scsi_type) = sysfs_of(meta.rdev())?;
    let inq = inquire(dev)?;
    if inq.device_type != scsi_type {
        return Err(format!(
            "{node}: INQUIRY reports device type {:02x}h, sysfs {scsi_type:02x}h",
            inq.device_type
        ));
    }
    Ok(Identity {
        node: node.to_string(),
        sysfs,
        scsi_type,
        vendor: inq.vendor,
        product: inq.product,
        serial: inq.serial,
    })
}

/// Opens and binds the drive `a` names.
pub fn bind(a: &DeviceArg) -> Result<Bound<LinuxDevice>, String> {
    let node = resolve_node(&a.path)?;
    let node_s = node
        .to_str()
        .ok_or_else(|| format!("{}: not UTF-8", node.display()))?
        .to_string();
    // The type first, from stat and sysfs alone: a node of the wrong kind
    // (the sg node of a disk, say) is not even opened.
    let st = fs::metadata(&node).map_err(|e| format!("stat {node_s}: {e}"))?;
    if !st.file_type().is_char_device() {
        return Err(format!("{node_s} is not a character device"));
    }
    let (_, t) = sysfs_of(st.rdev())?;
    check_type(t).map_err(|e| format!("{}: {e}", a.path.display()))?;
    let mut dev = LinuxDevice::open(&node, DeviceKind::Mmc)
        .map_err(|e| format!("cannot open {node_s}: {e}"))?;
    let meta = dev.metadata().map_err(|e| format!("fstat {node_s}: {e}"))?;
    if meta.rdev() != st.rdev() {
        return Err(format!("{node_s} changed while it was opened"));
    }
    let id = observe(&mut dev, &node_s)?;
    // Again from the opened descriptor: the node may have been replaced
    // between the stat and the open (a hot-plug reusing the minor number).
    check_type(id.scsi_type).map_err(|e| format!("{}: {e}", a.path.display()))?;
    let want = model_name(&a.model, "");
    if id.model() != want {
        return Err(format!(
            "{}: the drive is {:?}, not {want:?}; nothing was bound",
            a.path.display(),
            id.model()
        ));
    }
    let probe_node = node_s.clone();
    let probe = Box::new(move |d: &mut LinuxDevice| observe(d, &probe_node));
    Ok(Bound::new(dev, id, probe))
}

/// Binds every drive in `args`, refusing a drive named twice.
pub fn bind_all(args: &[DeviceArg]) -> Result<Vec<Bound<LinuxDevice>>, String> {
    let mut bound: Vec<Bound<LinuxDevice>> = Vec::new();
    for a in args {
        let b = bind(a)?;
        if let Some((prev, why)) = bound
            .iter()
            .find_map(|p| same_drive(&p.identity, &b.identity).map(|w| (p, w)))
        {
            return Err(format!(
                "{} and {} are one drive ({why}); name each drive once",
                prev.identity.label(),
                a.path.display()
            ));
        }
        bound.push(b);
    }
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_numbers() {
        // makedev(21, 3) and makedev(259, 70000).
        assert_eq!((dev_major(0x1503), dev_minor(0x1503)), (21, 3));
        let big = (259u64 << 8) | (70000 & 0xff) | ((70000u64 & !0xff) << 12);
        assert_eq!((dev_major(big), dev_minor(big)), (259, 70000));
    }

    #[test]
    fn only_optical_nodes() {
        // /dev/null exists but is no drive.
        let e = resolve_node(Path::new("/dev/null")).unwrap_err();
        assert!(e.contains("null: not an optical drive"), "{e}");
        assert!(numbered("sg12", "sg") && !numbered("sg", "sg") && !numbered("sgx", "sg"));
    }

    /// Outside /dev nothing is looked at, and existing and missing files
    /// give the same answer.
    #[test]
    fn paths_stay_in_dev() {
        let generic = |p: &str| {
            let e = resolve_node(Path::new(p)).unwrap_err();
            assert_eq!(e, not_in_dev(Path::new(p)), "{p}");
        };
        for p in [
            "relative/sg0",
            "/etc/passwd",
            "/nonexistent/sg0",
            "/dev",
            "/dev/",
            "/dev/../etc/passwd",
            "/dev/./sg0",
            "/dev/shm/../sg0",
            "/devx/sg0",
            "/dev/no-such-node",
            "/dev/null/x",
            // /dev/fd is a link to /proc/self/fd: not followed.
            "/dev/fd/0",
            "/dev/stdin",
        ] {
            generic(p);
        }
        let dev = Path::new("/dev");
        assert!(components_under(dev, Path::new("/dev/a/b")).is_some());
        assert!(components_under(dev, Path::new("/devx/a")).is_none());
        assert!(trusted_dir(&fs::symlink_metadata(dev).unwrap()));
        assert_eq!(
            join_lexically(Path::new("/dev/disk/by-id"), Path::new("../../sr0")),
            Some(PathBuf::from("/dev/sr0"))
        );
        assert_eq!(
            join_lexically(Path::new("/dev"), Path::new("../../..")),
            None
        );
        // /dev/shm is world-writable: never entered, whatever is in it (a
        // link to an existing file outside /dev, to a missing one, through
        // a directory and back, in a loop, even to /dev/null).
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        assert!(!trusted_dir(&fs::symlink_metadata(shm).unwrap()));
        let dir = shm.join(format!("ds-helper-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let link = |name: &str, to: &str| {
            let p = dir.join(name);
            let _ = fs::remove_file(&p);
            std::os::unix::fs::symlink(to, &p).unwrap();
            p.to_str().unwrap().to_string()
        };
        let out_exists = link("exists", "/etc/passwd");
        let out_missing = link("missing", "/root/nothing/here");
        let up = link("up", "../../etc/passwd");
        let lp = link("loop", "loop");
        let null = link("null", "/dev/null");
        let rel = link("rel", "../../null");
        for p in [&out_exists, &out_missing, &up, &lp, &null, &rel] {
            generic(p);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The walk in a tree of the test's own: links are followed through
    /// trusted directories, a world-writable directory is not entered.
    #[test]
    fn the_walk_enters_trusted_directories_only() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("ds-helper-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mode =
            |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        for d in ["a", "ww"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        mode(&root, 0o755);
        mode(&root.join("a"), 0o755);
        mode(&root.join("ww"), 0o777);
        fs::write(root.join("a/node"), b"").unwrap();
        fs::write(root.join("ww/node"), b"").unwrap();
        symlink("a/node", root.join("link")).unwrap();
        symlink("../a/node", root.join("a/up")).unwrap();
        symlink("ww/node", root.join("ww-link")).unwrap();
        symlink("/etc/passwd", root.join("out")).unwrap();
        // The test's tree is not root's: trust "not world-writable" here.
        let trusted = |m: &fs::Metadata| m.is_dir() && m.mode() & 0o002 == 0;
        let w = |p: &str| walk(&root, &root.join(p), &trusted);
        assert_eq!(w("link"), Some(root.join("a/node")));
        assert_eq!(w("a/up"), Some(root.join("a/node")));
        assert_eq!(w("a/node"), Some(root.join("a/node")));
        assert_eq!(w("ww/node"), None);
        assert_eq!(w("ww-link"), None);
        assert_eq!(w("out"), None);
        assert_eq!(w("missing"), None);
        // The world-writable directory itself, as the last name, is fine to
        // name (it is not entered); it is no drive node either.
        assert_eq!(w("ww"), Some(root.join("ww")));
        mode(&root, 0o777);
        assert_eq!(w("link"), None);
        mode(&root, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn names() {
        assert_eq!(classify("sg3"), Ok(Node::Generic));
        assert_eq!(classify("sr0"), Ok(Node::Optical));
        for disk in [
            "sda", "sdb1", "nvme0n1", "vda", "mmcblk0", "loop0", "dm-0", "md0",
        ] {
            assert!(
                classify(disk).unwrap_err().contains("block disks"),
                "{disk}"
            );
        }
        for tape in ["st0", "nst0"] {
            assert!(classify(tape).unwrap_err().contains("tape"), "{tape}");
        }
        for other in ["null", "sr", "sgx", "tty0"] {
            assert!(classify(other).is_err(), "{other}");
        }
    }
}
