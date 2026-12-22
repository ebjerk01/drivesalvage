// SPDX-License-Identifier: GPL-3.0-or-later
//! Writing a whole image to a block device (a USB stick, a memory card, a disk
//! the operator chose): the only place in drivesalvage that writes to a block
//! device, and only under [`Policy::WriteDevice`].
//!
//! Provenance: SBC-4 (T10/BSR INCITS 506) WRITE (10) 5.40 / WRITE (16) 5.42,
//! READ (10) 5.16 / READ (16) 5.18 and SYNCHRONIZE CACHE (10) 5.30 for what the
//! Linux `sd` driver sends for `write(2)`, `read(2)` and `fsync(2)` on a SCSI
//! (USB mass storage, UAS, SATA) block node; Linux man pages `open(2)`
//! (`O_EXCL` on block devices, `O_DIRECT` alignment), `pwrite(2)`, `fsync(2)`,
//! `lseek(2)` (`SEEK_END` on a block device gives its size). No other tool's
//! source was read.
//!
//! # Safety model
//!
//! - Every operation is listed in [`BLOCK_ALLOW_LIST`] with its effect and the
//!   standard clause behind it. Writes and the cache flush are
//!   [`Effect::WriteDevice`]; the read-back is [`Effect::Read`].
//! - [`BlockWriter::open`] applies the caller's policy **before** the device is
//!   opened: under [`Policy::ReadOnly`] (the default) or any other policy that
//!   does not permit [`Effect::WriteDevice`], nothing is opened at all.
//! - The only way to write is through a [`BlockWriter`], and the only way to get
//!   one is [`BlockWriter::open`]: the writer is the proof that the policy
//!   check passed (the same sealing idea as the crate's `Checked`).
//! - The device is opened `O_RDWR | O_EXCL | O_DIRECT` (std adds `O_CLOEXEC`).
//!   On a block device `O_EXCL` fails with `EBUSY` while the kernel holds it:
//!   a mounted filesystem on it, a device-mapper/LVM/MD user, active swap. So
//!   even a check the caller missed cannot write under a mounted filesystem.
//! - After the open, the descriptor itself is checked: it must be a block
//!   device with the device number and size the operator confirmed
//!   ([`Expected`]). A node that was replaced in the meantime is refused.
//! - Writes and reads must be whole logical blocks, inside the device, from a
//!   buffer aligned for `O_DIRECT` ([`AlignedBuf`]); nothing is written past
//!   the end.

#![cfg(target_os = "linux")]

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use drivesalvage_core::{Effect, Policy, Refused};

/// What a block-device operation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOp {
    /// `pwrite(2)` of whole logical blocks.
    Write,
    /// `fsync(2)`: the kernel flushes its cache and the device's write cache.
    Flush,
    /// `pread(2)` of whole logical blocks, for the read-back verify.
    Read,
}

/// One permitted block-device operation.
#[derive(Debug, PartialEq, Eq)]
pub struct BlockEntry {
    pub name: &'static str,
    pub effect: Effect,
    /// Standard and clause the operation and its effect come from.
    pub source: &'static str,
    pub op: BlockOp,
}

const BLOCK_ENTRIES: [BlockEntry; 3] = [
    BlockEntry {
        name: "BLOCK WRITE",
        effect: Effect::WriteDevice,
        source: "SBC-4 5.40 WRITE (10) / 5.42 WRITE (16), as the Linux sd driver issues them \
                 for pwrite(2) on the block node (O_DIRECT, whole logical blocks)",
        op: BlockOp::Write,
    },
    BlockEntry {
        name: "BLOCK FLUSH",
        effect: Effect::WriteDevice,
        source: "SBC-4 5.30 SYNCHRONIZE CACHE (10), as the Linux block layer issues it for \
                 fsync(2) on the block node",
        op: BlockOp::Flush,
    },
    BlockEntry {
        name: "BLOCK READ",
        effect: Effect::Read,
        source: "SBC-4 5.16 READ (10) / 5.18 READ (16), as the Linux sd driver issues them \
                 for pread(2) on the block node (O_DIRECT)",
        op: BlockOp::Read,
    },
];

/// Compile-time proof that every entry cites its source and that the writing
/// operations are [`Effect::WriteDevice`] and the read [`Effect::Read`].
const fn entries_consistent(entries: &[BlockEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];
        let ok = match e.op {
            BlockOp::Write | BlockOp::Flush => matches!(e.effect, Effect::WriteDevice),
            BlockOp::Read => matches!(e.effect, Effect::Read),
        };
        if !ok || e.source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(entries_consistent(&BLOCK_ENTRIES));

/// The static block-device allow-list.
pub static BLOCK_ALLOW_LIST: &[BlockEntry] = &BLOCK_ENTRIES;

fn entry(op: BlockOp) -> &'static BlockEntry {
    BLOCK_ALLOW_LIST
        .iter()
        .find(|e| e.op == op)
        .expect("every BlockOp is listed")
}

/// Alignment of [`AlignedBuf`]: enough for `O_DIRECT` on every logical block
/// size Linux supports (512 to 4096).
pub const DIRECT_ALIGN: usize = 4096;

/// A zeroed buffer whose start is aligned to [`DIRECT_ALIGN`] bytes, without
/// `unsafe`: a larger `Vec` is allocated and the aligned window used.
pub struct AlignedBuf {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl AlignedBuf {
    /// A zeroed buffer of `len` bytes.
    pub fn new(len: usize) -> AlignedBuf {
        let storage = vec![0u8; len + DIRECT_ALIGN];
        let addr = storage.as_ptr() as usize;
        let offset = (DIRECT_ALIGN - addr % DIRECT_ALIGN) % DIRECT_ALIGN;
        AlignedBuf {
            storage,
            offset,
            len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }
}

impl fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AlignedBuf({} bytes)", self.len)
    }
}

/// What the operator confirmed about the target, checked again on the opened
/// descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    /// `st_rdev` of the block device (major and minor).
    pub rdev: u64,
    /// Size in bytes.
    pub size_bytes: u64,
    /// Logical block size in bytes (512 or 4096 usually).
    pub logical_block_size: u32,
}

/// Why a block-device operation did not happen or failed.
#[derive(Debug)]
pub enum BlockError {
    /// The policy refused the operation. Nothing was opened or written.
    Refused { refused: Refused, detail: String },
    /// The device is held by the kernel (mounted, used by device mapper, LVM,
    /// MD or swap): `open` with `O_EXCL` failed with `EBUSY`. Nothing was
    /// written.
    Busy(PathBuf),
    /// The node is not what the operator confirmed (not a block device, another
    /// device number or size). Nothing was written.
    Mismatch(String),
    /// A request that is not whole logical blocks, not aligned, or past the end.
    /// Nothing was sent.
    BadRequest(String),
    /// The system call failed.
    Io(io::Error),
}

impl BlockError {
    /// True if nothing reached the device.
    pub fn is_pre_io(&self) -> bool {
        !matches!(self, BlockError::Io(_))
    }
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockError::Refused { refused, detail } => write!(f, "{refused} ({detail})"),
            BlockError::Busy(p) => write!(
                f,
                "{} is in use by the kernel (a mounted filesystem, device mapper / LVM, MD \
                 RAID or swap): exclusive open failed with EBUSY; unmount or release it first",
                p.display()
            ),
            BlockError::Mismatch(s) => write!(f, "target changed or is not as confirmed: {s}"),
            BlockError::BadRequest(s) => write!(f, "request rejected before I/O: {s}"),
            BlockError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BlockError {}

impl From<io::Error> for BlockError {
    fn from(e: io::Error) -> Self {
        BlockError::Io(e)
    }
}

/// An exclusively opened block device that may be written. Holding one is the
/// proof that [`Policy::WriteDevice`] was checked.
#[derive(Debug)]
pub struct BlockWriter {
    file: File,
    path: PathBuf,
    expected: Expected,
    writes: u64,
    flushes: u64,
    reads: u64,
}

fn check_policy(policy: Policy, op: BlockOp, detail: String) -> Result<(), BlockError> {
    let e = entry(op);
    policy
        .check(e.name, e.effect)
        .map_err(|refused| BlockError::Refused { refused, detail })
}

impl BlockWriter {
    /// Checks `policy` (it must permit [`Effect::WriteDevice`]), then opens
    /// `path` `O_RDWR | O_EXCL | O_DIRECT` and checks that the descriptor is a
    /// block device with the device number and size in `expected`.
    ///
    /// Under any policy other than [`Policy::WriteDevice`] the call returns
    /// [`BlockError::Refused`] without touching `path`.
    pub fn open(
        path: &Path,
        policy: Policy,
        expected: Expected,
    ) -> Result<BlockWriter, BlockError> {
        check_policy(
            policy,
            BlockOp::Write,
            format!("open {} for writing", path.display()),
        )?;
        let lbs = expected.logical_block_size;
        if lbs == 0 || !lbs.is_power_of_two() || lbs as usize > DIRECT_ALIGN {
            return Err(BlockError::BadRequest(format!(
                "logical block size {lbs} is not a power of two up to {DIRECT_ALIGN}"
            )));
        }
        // Refuse anything that is not a block device before opening it.
        let md = std::fs::metadata(path)?;
        if !md.file_type().is_block_device() {
            return Err(BlockError::Mismatch(format!(
                "{} is not a block device",
                path.display()
            )));
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_EXCL | libc::O_DIRECT)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                return Err(BlockError::Busy(path.to_path_buf()))
            }
            Err(e) => return Err(BlockError::Io(e)),
        };
        let md = file.metadata()?;
        if !md.file_type().is_block_device() {
            return Err(BlockError::Mismatch(format!(
                "{} is no longer a block device",
                path.display()
            )));
        }
        if md.rdev() != expected.rdev {
            return Err(BlockError::Mismatch(format!(
                "{} is device {}:{}, not the confirmed {}:{}",
                path.display(),
                major(md.rdev()),
                minor(md.rdev()),
                major(expected.rdev),
                minor(expected.rdev)
            )));
        }
        let size = file.seek(SeekFrom::End(0))?;
        file.seek(SeekFrom::Start(0))?;
        if size != expected.size_bytes {
            return Err(BlockError::Mismatch(format!(
                "{} has {size} bytes, not the confirmed {}",
                path.display(),
                expected.size_bytes
            )));
        }
        Ok(BlockWriter {
            file,
            path: path.to_path_buf(),
            expected,
            writes: 0,
            flushes: 0,
            reads: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size_bytes(&self) -> u64 {
        self.expected.size_bytes
    }

    pub fn logical_block_size(&self) -> u32 {
        self.expected.logical_block_size
    }

    /// Number of (write, flush, read) calls that reached the device.
    pub fn counts(&self) -> (u64, u64, u64) {
        (self.writes, self.flushes, self.reads)
    }

    fn check_range(&self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        let lbs = u64::from(self.expected.logical_block_size);
        let len = buf.len() as u64;
        if len == 0 || !offset.is_multiple_of(lbs) || !len.is_multiple_of(lbs) {
            return Err(BlockError::BadRequest(format!(
                "offset {offset} and length {len} must be nonzero multiples of the {lbs}-byte \
                 logical block"
            )));
        }
        if !(buf.as_ptr() as usize).is_multiple_of(DIRECT_ALIGN) {
            return Err(BlockError::BadRequest(
                "buffer is not aligned for O_DIRECT; use AlignedBuf".into(),
            ));
        }
        match offset.checked_add(len) {
            Some(end) if end <= self.expected.size_bytes => Ok(()),
            _ => Err(BlockError::BadRequest(format!(
                "{len} bytes at {offset} would pass the end of the {}-byte device",
                self.expected.size_bytes
            ))),
        }
    }

    /// Writes `buf` (whole logical blocks, aligned) at byte `offset`.
    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.check_range(offset, buf)?;
        self.writes += 1;
        self.file.write_all_at(buf, offset)?;
        Ok(())
    }

    /// `fsync(2)`: everything written reaches the medium (the device's write
    /// cache is flushed too).
    pub fn flush(&mut self) -> Result<(), BlockError> {
        self.flushes += 1;
        self.file.sync_all()?;
        Ok(())
    }

    /// Reads whole logical blocks at `offset` into `buf` (aligned), bypassing
    /// the page cache (`O_DIRECT`), for verifying what was written.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.check_range(offset, buf)?;
        self.reads += 1;
        self.file.read_exact_at(buf, offset)?;
        Ok(())
    }
}

/// Major number of a Linux `dev_t`.
pub fn major(dev: u64) -> u64 {
    ((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0fff)
}

/// Minor number of a Linux `dev_t`.
pub fn minor(dev: u64) -> u64 {
    ((dev >> 12) & 0xffff_ff00) | (dev & 0xff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected() -> Expected {
        Expected {
            rdev: 0,
            size_bytes: 1 << 20,
            logical_block_size: 512,
        }
    }

    #[test]
    fn table_cites_sbc_and_classifies_effects() {
        assert_eq!(BLOCK_ALLOW_LIST.len(), 3);
        for e in BLOCK_ALLOW_LIST {
            assert!(e.source.starts_with("SBC-4 5."), "{}", e.name);
        }
        assert_eq!(entry(BlockOp::Write).effect, Effect::WriteDevice);
        assert_eq!(entry(BlockOp::Flush).effect, Effect::WriteDevice);
        assert_eq!(entry(BlockOp::Read).effect, Effect::Read);
    }

    #[test]
    fn other_policies_refuse_before_any_open() {
        // A path that does not exist: a refusal (not NotFound) proves the policy
        // ran before anything touched the file system.
        let p = Path::new("/nonexistent/drivesalvage-blockdev-test");
        for policy in [
            Policy::ReadOnly,
            Policy::ReadOnlyWithDriveState,
            Policy::WriteMedium,
        ] {
            match BlockWriter::open(p, policy, expected()) {
                Err(BlockError::Refused { refused, .. }) => {
                    assert_eq!(refused.effect, Effect::WriteDevice);
                    assert_eq!(refused.policy, policy);
                    assert_eq!(refused.command, "BLOCK WRITE");
                }
                other => panic!("{policy:?}: {other:?}"),
            }
        }
        // The write policy gets past the check and then fails on the path.
        match BlockWriter::open(p, Policy::WriteDevice, expected()) {
            Err(BlockError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn regular_files_are_never_opened_for_writing() {
        let p = std::env::temp_dir().join(format!("drivesalvage-blockdev-{}", std::process::id()));
        std::fs::write(&p, vec![7u8; 4096]).unwrap();
        let r = BlockWriter::open(&p, Policy::WriteDevice, expected());
        let after = std::fs::read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(matches!(r, Err(BlockError::Mismatch(_))), "{r:?}");
        assert_eq!(after, vec![7u8; 4096]);
    }

    #[test]
    fn bad_block_sizes_are_rejected() {
        let p = Path::new("/nonexistent/x");
        for lbs in [0, 513, 8192] {
            let e = Expected {
                logical_block_size: lbs,
                ..expected()
            };
            let r = BlockWriter::open(p, Policy::WriteDevice, e);
            assert!(matches!(r, Err(BlockError::BadRequest(_))), "{lbs}: {r:?}");
        }
    }

    #[test]
    fn aligned_buffers() {
        for len in [0usize, 1, 512, 4096, 4 << 20] {
            let mut b = AlignedBuf::new(len);
            assert_eq!(b.len(), len);
            assert_eq!(b.as_slice().as_ptr() as usize % DIRECT_ALIGN, 0);
            assert!(b.as_slice().iter().all(|&x| x == 0));
            if len > 0 {
                b.as_mut_slice()[len - 1] = 1;
                assert_eq!(b.as_slice()[len - 1], 1);
            }
        }
    }

    #[test]
    fn dev_numbers() {
        // makedev(8, 16) = /dev/sdb
        let d = (8u64 << 8) | 16;
        assert_eq!((major(d), minor(d)), (8, 16));
    }
}
