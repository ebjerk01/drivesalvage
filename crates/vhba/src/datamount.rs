// SPDX-License-Identifier: GPL-3.0-or-later
//! Data mounts without vhba: an image's 2048-byte user-data view as a file
//! (FUSE), attached read-only as a loop device through udisks2 and mounted.
//!
//! The view is one data track (the first by default) of any image the formats
//! crate opens, or of a `.dsr` project: track start (index 1) to track end, 2048
//! bytes of user data per sector, through the same medium (and optional replay)
//! a virtual drive would use. A sector that cannot be read (replayed damage, a
//! Mode 2 Form 2 sector, a missing file) fails the read with EIO; the file is
//! opened with direct I/O, so a read that reaches a bad sector returns the good
//! sectors before it and the next read fails, and nothing is ever zero-filled.
//!
//! udisks2's `Manager.LoopSetup` takes an open file descriptor, so the loop
//! device reads through the FUSE file without other users getting access to
//! it. polkit allows loop setup and mounting for the active local session; from
//! SSH or a service without a session it refuses, and [`attach`] says so.
//!
//! Provenance: the FUSE protocol through the `fuser` crate (MIT); the udisks2
//! D-Bus API from its public reference documentation
//! (org.freedesktop.UDisks2.Manager.LoopSetup, .Filesystem.Mount/Unmount,
//! .Loop.Delete, .Loop BackingFile); MMC-6 for which sectors carry 2048 bytes of
//! user data. Original code.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::medium::{self, DriveSpec};

/// User data bytes per sector.
pub const USER: u64 = 2048;
/// The most sectors one FUSE read asks the medium for.
const MAX_READ_SECTORS: u64 = 512;

/// What to expose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSpec {
    /// The medium (image or `.dsr`, replay); the vendor is not used.
    pub source: DriveSpec,
    /// Track number; the first data track when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u8>,
    /// Let root open the file too (FUSE `allow_other`, checked by us for root
    /// only). Needs `user_allow_other` in /etc/fuse.conf unless running as root.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_root: bool,
}

/// The track a view covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewTrack {
    pub track: u8,
    pub first_lba: i64,
    pub sectors: u64,
}

/// Chooses the track: `want`, or the first data track.
pub fn choose_track(
    m: &drivesalvage_vdrive::Medium,
    want: Option<u8>,
) -> Result<ViewTrack, String> {
    let l = m.layout();
    let t = match want {
        Some(n) => l
            .tracks
            .iter()
            .find(|t| t.number == n)
            .ok_or_else(|| format!("the image has no track {n}"))?,
        None => l
            .tracks
            .iter()
            .find(|t| t.mode.is_data())
            .ok_or("the image has no data track (an audio CD has no files to mount)")?,
    };
    if !t.mode.is_data() {
        return Err(format!("track {} is an audio track", t.number));
    }
    let first = t.start();
    let sectors = u64::try_from(t.end - first).unwrap_or(0);
    if sectors == 0 {
        return Err(format!("track {} is empty", t.number));
    }
    Ok(ViewTrack {
        track: t.number,
        first_lba: first,
        sectors,
    })
}

struct ReadReq {
    lba: i64,
    count: u64,
    reply: Sender<Result<Vec<u8>, i32>>,
}

/// The medium's user data, `count` sectors from `lba`: the sectors up to the
/// first that fails; an error only when the first one fails.
fn read_run(m: &mut drivesalvage_vdrive::Medium, lba: i64, count: u64) -> Result<Vec<u8>, i32> {
    let mut out = Vec::with_capacity((count * USER) as usize);
    for i in 0..count {
        match m.read_user(lba + i as i64) {
            Ok(d) if d.len() == USER as usize => out.extend_from_slice(&d),
            _ if i == 0 => return Err(libc::EIO),
            _ => break,
        }
    }
    Ok(out)
}

const ROOT: u64 = 1;
const FILE: u64 = 2;

struct DataFs {
    name: OsString,
    size: u64,
    first_lba: i64,
    tx: Mutex<Sender<ReadReq>>,
    uid: u32,
    gid: u32,
    time: SystemTime,
}

impl DataFs {
    fn attr(&self, ino: u64) -> fuser::FileAttr {
        let file = ino == FILE;
        fuser::FileAttr {
            ino: fuser::INodeNo(ino),
            size: if file { self.size } else { 0 },
            blocks: if file { self.size.div_ceil(512) } else { 0 },
            atime: self.time,
            mtime: self.time,
            ctime: self.time,
            crtime: self.time,
            kind: if file {
                fuser::FileType::RegularFile
            } else {
                fuser::FileType::Directory
            },
            perm: if file { 0o444 } else { 0o555 },
            nlink: if file { 1 } else { 2 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: USER as u32,
            flags: 0,
        }
    }

    /// Reads `size` bytes at `offset`: whole sectors from the worker, sliced.
    fn read_at(&self, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        if offset >= self.size {
            return Ok(Vec::new());
        }
        let end = (offset + u64::from(size)).min(self.size);
        let first = offset / USER;
        let last = end.div_ceil(USER);
        let count = (last - first).min(MAX_READ_SECTORS);
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .lock()
            .map_err(|_| libc::EIO)?
            .send(ReadReq {
                lba: self.first_lba + first as i64,
                count,
                reply: rtx,
            })
            .map_err(|_| libc::EIO)?;
        let data = rrx.recv().map_err(|_| libc::EIO)??;
        let skip = (offset - first * USER) as usize;
        if data.len() <= skip {
            return Err(libc::EIO);
        }
        let want = (end - offset) as usize;
        let have = (data.len() - skip).min(want);
        Ok(data[skip..skip + have].to_vec())
    }
}

fn errno(e: i32) -> fuser::Errno {
    match e {
        libc::ENOENT => fuser::Errno::ENOENT,
        libc::EROFS => fuser::Errno::EROFS,
        _ => fuser::Errno::EIO,
    }
}

const TTL: Duration = Duration::from_secs(60);

impl fuser::Filesystem for DataFs {
    fn lookup(
        &self,
        _req: &fuser::Request,
        parent: fuser::INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        if parent.0 == ROOT && name == self.name {
            reply.entry(&TTL, &self.attr(FILE), fuser::Generation(0));
        } else {
            reply.error(fuser::Errno::ENOENT);
        }
    }

    fn getattr(
        &self,
        _req: &fuser::Request,
        ino: fuser::INodeNo,
        _fh: Option<fuser::FileHandle>,
        reply: fuser::ReplyAttr,
    ) {
        match ino.0 {
            ROOT | FILE => reply.attr(&TTL, &self.attr(ino.0)),
            _ => reply.error(fuser::Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &fuser::Request,
        ino: fuser::INodeNo,
        flags: fuser::OpenFlags,
        _kill_suid_gid: bool,
        reply: fuser::ReplyOpen,
    ) {
        if ino.0 != FILE {
            reply.error(fuser::Errno::EISDIR);
            return;
        }
        if flags.acc_mode() != fuser::OpenAccMode::O_RDONLY {
            reply.error(fuser::Errno::EROFS);
            return;
        }
        reply.opened(fuser::FileHandle(0), fuser::FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _req: &fuser::Request,
        ino: fuser::INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyData,
    ) {
        if ino.0 != FILE {
            reply.error(fuser::Errno::EISDIR);
            return;
        }
        match self.read_at(offset, size) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdir(
        &self,
        _req: &fuser::Request,
        ino: fuser::INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        mut reply: fuser::ReplyDirectory,
    ) {
        if ino.0 != ROOT {
            reply.error(fuser::Errno::ENOTDIR);
            return;
        }
        let entries: [(u64, fuser::FileType, &OsStr); 3] = [
            (ROOT, fuser::FileType::Directory, OsStr::new(".")),
            (ROOT, fuser::FileType::Directory, OsStr::new("..")),
            (FILE, fuser::FileType::RegularFile, &self.name),
        ];
        for (i, (ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(fuser::INodeNo(*ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

/// A data view in service: the FUSE mount and the worker that owns the medium.
pub struct DataView {
    pub id: u32,
    pub spec: DataSpec,
    pub mountpoint: PathBuf,
    pub file: PathBuf,
    pub track: ViewTrack,
    pub notes: Vec<String>,
    pub replay: Option<String>,
    session: Option<fuser::BackgroundSession>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DataView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DataView({} at {})", self.id, self.file.display())
    }
}

/// A data view as `vdrive list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataInfo {
    pub id: u32,
    pub spec: DataSpec,
    /// The user-data file.
    pub file: PathBuf,
    pub track: ViewTrack,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Loop devices udisks set up over the file, and where they are mounted
    /// (filled in by the client; the daemon does not know).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<Attached>,
}

fn file_name(spec: &DataSpec, track: u8) -> String {
    let stem = spec
        .source
        .image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "disc".into());
    let clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    format!("{clean}-track{track:02}.iso")
}

/// Unmounts a stale FUSE mount left by a daemon that died (lazy, best effort).
fn clear_stale(dir: &Path) {
    if let Err(e) = std::fs::read_dir(dir) {
        if e.raw_os_error() == Some(libc::ENOTCONN) {
            let _ = std::process::Command::new("fusermount3")
                .args(["-u", "-z"])
                .arg(dir)
                .status();
        }
    }
}

impl DataView {
    /// Opens the medium and mounts its user-data view under `base/<id>`.
    pub fn start(id: u32, spec: DataSpec, base: &Path) -> Result<DataView, String> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel::<ReadReq>();
        let src = spec.source.clone();
        let want = spec.track;
        let worker = std::thread::Builder::new()
            .name(format!("vdata-{id}"))
            .spawn(move || {
                let mut loaded = match medium::open(&src) {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let t = match choose_track(&loaded.medium, want) {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok((t, loaded.notes.clone(), loaded.replay.clone())));
                while let Ok(r) = rx.recv() {
                    let _ = r.reply.send(read_run(&mut loaded.medium, r.lba, r.count));
                }
            })
            .map_err(|e| format!("cannot start a thread: {e}"))?;
        let (track, notes, replay) = match ready_rx.recv() {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                let _ = worker.join();
                return Err(e);
            }
            Err(_) => return Err("the data view worker ended early".into()),
        };
        let mountpoint = base.join(id.to_string());
        clear_stale(&mountpoint);
        if let Some(d) = base.parent() {
            crate::paths::private_dir(d)?;
        }
        crate::paths::private_dir(base)?;
        crate::paths::private_dir(&mountpoint)?;
        let name = file_name(&spec, track.track);
        let fs = DataFs {
            name: OsString::from(&name),
            size: track.sectors * USER,
            first_lba: track.first_lba,
            tx: Mutex::new(tx),
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            time: std::fs::metadata(&spec.source.image)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        };
        let mut cfg = fuser::Config::default();
        cfg.mount_options = vec![
            fuser::MountOption::RO,
            fuser::MountOption::NoDev,
            fuser::MountOption::NoSuid,
            fuser::MountOption::NoExec,
            fuser::MountOption::FSName(format!("drivesalvage:{}", spec.source.image.display())),
            fuser::MountOption::Subtype("drivesalvage-vdrive".into()),
            fuser::MountOption::AutoUnmount,
        ];
        if spec.allow_root {
            cfg.acl = fuser::SessionACL::RootAndOwner;
        }
        let session = fuser::spawn_mount(fs, &mountpoint, &cfg).map_err(|e| {
            let hint = if spec.allow_root {
                " (--allow-root needs `user_allow_other` in /etc/fuse.conf)"
            } else {
                " (needs fuse3 with fusermount3 on PATH; an AppArmor profile may limit where \
                 fusermount3 mounts: data views go under $XDG_RUNTIME_DIR)"
            };
            format!(
                "cannot mount the FUSE view at {}: {e}{hint}",
                mountpoint.display()
            )
        })?;
        Ok(DataView {
            id,
            file: mountpoint.join(&name),
            mountpoint,
            spec,
            track,
            notes,
            replay,
            session: Some(session),
            worker: Some(worker),
        })
    }

    pub fn info(&self) -> DataInfo {
        DataInfo {
            id: self.id,
            spec: self.spec.clone(),
            file: self.file.clone(),
            track: self.track.clone(),
            bytes: self.track.sectors * USER,
            replay: self.replay.clone(),
            notes: self.notes.clone(),
            attached: Vec::new(),
        }
    }

    /// Unmounts the view (lazily if it is busy) and stops the worker.
    pub fn stop(&mut self) -> Result<(), String> {
        let mut err = None;
        if let Some(s) = self.session.take() {
            if let Err(e) = s.umount_and_join() {
                err = Some(format!("unmounting {}: {e}", self.mountpoint.display()));
            }
        }
        if let Some(w) = self.worker.take() {
            // The worker ends when the file system (and its sender) is gone.
            if err.is_none() {
                let _ = w.join();
            }
        }
        let _ = std::fs::remove_dir(&self.mountpoint);
        err.map_or(Ok(()), Err)
    }
}

impl Drop for DataView {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// A loop device over a data view, and its mount points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attached {
    /// `/dev/loopN`.
    pub device: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounted_at: Vec<PathBuf>,
}

/// The udisks2 side: loop devices and mounts, from the caller's own session.
pub mod udisks {
    use std::collections::HashMap;
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, Value};

    use super::Attached;

    const SERVICE: &str = "org.freedesktop.UDisks2";
    const BLOCK: &str = "org.freedesktop.UDisks2.Block";
    const FS: &str = "org.freedesktop.UDisks2.Filesystem";
    const LOOP: &str = "org.freedesktop.UDisks2.Loop";

    /// An error, with polkit refusals explained.
    fn explain(what: &str, e: zbus::Error) -> String {
        let s = e.to_string();
        if s.contains("NotAuthorized")
            || s.contains("not authorized")
            || s.contains("Not authorized")
        {
            format!(
                "udisks refused to {what}: polkit allows it only for the active local session \
                 (this process is not in one, e.g. over SSH or in a service). Run the command \
                 from the desktop session, or attach the file as root: `sudo losetup -r -f \
                 --show FILE` then `sudo mount -o ro /dev/loopN DIR` (root can open the file \
                 only with --allow-root). udisks said: {s}"
            )
        } else {
            format!("udisks could not {what}: {s}")
        }
    }

    fn conn() -> Result<Connection, String> {
        Connection::system()
            .map_err(|e| format!("cannot reach the system D-Bus (is udisks2 running?): {e}"))
    }

    fn bytes_path(v: &[u8]) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
        PathBuf::from(std::ffi::OsStr::from_bytes(&v[..end]))
    }

    /// Sets up a read-only loop device over `file` and mounts it. Returns the
    /// loop device and mount point. If mounting fails, the loop device is
    /// removed again.
    pub fn attach(file: &Path) -> Result<Attached, String> {
        let c = conn()?;
        let f = std::fs::File::open(file)
            .map_err(|e| format!("cannot open {}: {e}", file.display()))?;
        let mgr = Proxy::new(
            &c,
            SERVICE,
            "/org/freedesktop/UDisks2/Manager",
            "org.freedesktop.UDisks2.Manager",
        )
        .map_err(|e| explain("connect", e))?;
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("read-only", Value::Bool(true));
        let obj: OwnedObjectPath = mgr
            .call("LoopSetup", &(zbus::zvariant::Fd::from(f.as_fd()), &opts))
            .map_err(|e| explain("set up a loop device", e))?;
        drop(f);
        let block = Proxy::new(&c, SERVICE, obj.as_str(), BLOCK)
            .map_err(|e| explain("read the loop device", e))?;
        let device = block
            .get_property::<Vec<u8>>("Device")
            .map(|v| bytes_path(&v))
            .unwrap_or_else(|_| PathBuf::from(obj.as_str()));
        // udisks probes the new device for a file system; wait for it.
        let end = Instant::now() + Duration::from_secs(10);
        let mount = loop {
            let fs = Proxy::new(&c, SERVICE, obj.as_str(), FS).map_err(|e| explain("mount", e))?;
            if fs.get_property::<Vec<Vec<u8>>>("MountPoints").is_ok() {
                let mut mo: HashMap<&str, Value<'_>> = HashMap::new();
                mo.insert("options", Value::from("ro"));
                match fs.call::<_, _, String>("Mount", &(&mo,)) {
                    Ok(p) => break Ok(PathBuf::from(p)),
                    Err(e) => break Err(explain("mount the file system", e)),
                }
            }
            if Instant::now() >= end {
                break Err("udisks found no file system on the data view (is the track an ISO 9660 or UDF file system?)".to_string());
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        match mount {
            Ok(p) => Ok(Attached {
                device,
                mounted_at: vec![p],
            }),
            Err(e) => {
                let _ = delete_loop(&c, obj.as_str());
                Err(format!(
                    "{e} (the loop device {} was removed again)",
                    device.display()
                ))
            }
        }
    }

    fn delete_loop(c: &Connection, obj: &str) -> Result<(), String> {
        let l =
            Proxy::new(c, SERVICE, obj, LOOP).map_err(|e| explain("remove the loop device", e))?;
        let o: HashMap<&str, Value<'_>> = HashMap::new();
        l.call::<_, _, ()>("Delete", &(&o,))
            .map_err(|e| explain("remove the loop device", e))
    }

    /// The udisks loop objects whose backing file is `file`.
    fn loops_of(c: &Connection, file: &Path) -> Result<Vec<String>, String> {
        let objects = zbus::blocking::fdo::ObjectManagerProxy::builder(c)
            .destination(SERVICE)
            .and_then(|b| b.path("/org/freedesktop/UDisks2"))
            .and_then(|b| b.build())
            .map_err(|e| explain("list devices", e))?
            .get_managed_objects()
            .map_err(|e| explain("list devices", e.into()))?;
        let mut out = Vec::new();
        for (path, ifaces) in objects {
            if !ifaces.keys().any(|k| k.as_str() == LOOP) {
                continue;
            }
            let l = Proxy::new(c, SERVICE, path.as_str(), LOOP)
                .map_err(|e| explain("read a loop device", e))?;
            if let Ok(b) = l.get_property::<Vec<u8>>("BackingFile") {
                if bytes_path(&b) == file {
                    out.push(path.to_string());
                }
            }
        }
        Ok(out)
    }

    /// The loop devices over `file` and their mounts.
    pub fn attached(file: &Path) -> Result<Vec<Attached>, String> {
        let c = conn()?;
        let mut out = Vec::new();
        for obj in loops_of(&c, file)? {
            let block =
                Proxy::new(&c, SERVICE, obj.as_str(), BLOCK).map_err(|e| explain("read", e))?;
            let device = block
                .get_property::<Vec<u8>>("Device")
                .map(|v| bytes_path(&v))
                .unwrap_or_default();
            let mounted_at = Proxy::new(&c, SERVICE, obj.as_str(), FS)
                .ok()
                .and_then(|fs| fs.get_property::<Vec<Vec<u8>>>("MountPoints").ok())
                .map(|v| v.iter().map(|m| bytes_path(m)).collect())
                .unwrap_or_default();
            out.push(Attached { device, mounted_at });
        }
        Ok(out)
    }

    /// Unmounts and removes every udisks loop device over `file`.
    pub fn detach(file: &Path) -> Result<usize, String> {
        let c = conn()?;
        let loops = loops_of(&c, file)?;
        for obj in &loops {
            if let Ok(fs) = Proxy::new(&c, SERVICE, obj.as_str(), FS) {
                if fs
                    .get_property::<Vec<Vec<u8>>>("MountPoints")
                    .is_ok_and(|m| !m.is_empty())
                {
                    let o: HashMap<&str, Value<'_>> = HashMap::new();
                    fs.call::<_, _, ()>("Unmount", &(&o,))
                        .map_err(|e| explain("unmount the data view", e))?;
                }
            }
            delete_loop(&c, obj)?;
        }
        Ok(loops.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_vdrive::Medium;

    #[test]
    fn user_data_reads_stop_at_the_first_bad_sector() {
        let dir = std::env::temp_dir().join(format!("ds-vhba-data-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("d.iso");
        let data: Vec<u8> = (0..20 * 2048u32).map(|i| (i / 2048) as u8).collect();
        std::fs::write(&iso, &data).unwrap();
        let mut m = Medium::open(&iso, None).unwrap();
        let bad: Vec<std::ops::Range<i64>> = std::iter::once(5..7).collect();
        m.set_replay(drivesalvage_vdrive::Replay::from_bad_ranges(bad, "t"))
            .unwrap();
        let t = choose_track(&m, None).unwrap();
        assert_eq!(
            t,
            ViewTrack {
                track: 1,
                first_lba: 0,
                sectors: 20
            }
        );
        assert!(choose_track(&m, Some(2)).is_err());
        assert_eq!(read_run(&mut m, 0, 3).unwrap(), data[..3 * 2048]);
        assert_eq!(read_run(&mut m, 3, 4).unwrap().len(), 2 * 2048);
        assert_eq!(read_run(&mut m, 5, 1), Err(libc::EIO));
        assert_eq!(read_run(&mut m, 7, 2).unwrap(), data[7 * 2048..9 * 2048]);
        assert_eq!(read_run(&mut m, 19, 5).unwrap().len(), 2048);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn view_file_names_are_safe() {
        let mut s = DataSpec {
            source: DriveSpec::new("/x/My Disc (1).cue"),
            track: None,
            allow_root: false,
        };
        assert_eq!(file_name(&s, 1), "My_Disc__1_-track01.iso");
        s.source.image = PathBuf::from("/");
        assert_eq!(file_name(&s, 2), "disc-track02.iso");
    }
}
