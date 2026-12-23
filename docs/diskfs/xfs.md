<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# XFS

drivesalvage reads XFS volumes from a rescued image (with its GNU ddrescue
mapfile, if the disk had bad areas). It lists every file with where its
bytes are and whether each byte was rescued, copies files out (damaged ones
with zero-filled holes and a `.damage.json` sidecar), and finds deleted
files in directory free space and in the journal. It only reads: the image
is never changed and the journal is never replayed onto it.

The reader is `drivesalvage_diskfs::xfs` (`probe`, `analyze`), used through
`analyze_volume` by the `drivesalvage disk` command and the app; see
[DISKFS.md](../DISKFS.md) for the commands.

## What is supported

| Area | Support |
|---|---|
| Versions | v4 and v5 (metadata checksums); sector sizes 512 B to 32 KiB, block sizes 512 B to 64 KiB, directory blocks up to 64 KiB |
| Features | ftype, sparse inodes, big timestamps (`bigtime`), 64-bit extent counters (`nrext64`), `meta_uuid`, reflink and rmap (read past), the metadata directory tree (its inodes are not listed as files) |
| Files | extent lists and extent B+trees of any depth, unwritten extents (read as zeros), holes, large files |
| Directories | short-form (in the inode), block, leaf, node and B+tree directories (read through their data blocks, which covers all of them) |
| Other entries | short and long symlinks (target shown), devices, FIFOs and sockets (listed, not extracted), hard links (one entry per name) |
| Metadata | label, UUID, block, inode and directory block sizes, allocation groups, inode and free block counts, feature list, log location and size, nanosecond timestamps |
| Checksums | v5: superblock, inodes, AG inode headers, inode B+tree blocks, extent B+tree blocks, directory blocks and remote symlink blocks are checked; a mismatch is reported as a warning and the data is still used |

Not read: the realtime section (on another device; files stored there are
listed but their data is not, and the listing says so), an external log
device (the listing reflects the last checkpoint), extended attributes.
A volume that was not cleanly unmounted is read as its last checkpoint left
it; the journal is not replayed.

## Damage

- **Superblock**: when the primary superblock is unreadable or fails its
  checksum, a secondary copy is used: the one at the start of AG 1 (found
  from the AG 0 free space header's length), else the first valid copy at an
  AG start in the first 4 GiB. The listing says which; its counters may be
  out of date.
- **Inodes**: an inode that was not rescued is listed (by its name) with
  state `unknown` and not extracted; the rest is unaffected.
- **Directories**: an unreadable directory block is listed as a lost area
  (`<directory block N>`). Files and folders whose names were there are
  still found: the inode B+tree of every allocation group is walked for
  inodes in use that no directory reached, and they are listed under
  `/lost+found-recovered/#INODE` (folders with everything inside them, by
  name). This also covers an unreadable root directory.
- **Extent B+trees**: an unreadable B+tree block makes the file `damaged`;
  the bytes it would have located are reported as bad and zero-filled.
- **File data**: bytes in unrescued areas are reported per file (exact byte
  ranges) and zero-filled on extraction.

## Deleted files

When Linux deletes a file on XFS it frees the inode and **clears its block
map and size**; a short-form directory (a small folder kept inside its
inode) is compacted so the name disappears, and a directory block that
becomes empty is freed. The volume itself therefore keeps little. With
deleted files requested, drivesalvage collects what is left:

1. **Names** from the free space inside directory blocks (a removed entry
   keeps its name and the low 32 bits of its inode number), from freed
   directory blocks still in free space (found through the free space
   B+trees; up to 2 GiB of it is read, the smallest free extents first),
   and from older copies of directories in the **journal**.
2. **Block maps and exact sizes** from older copies of the inode in the
   journal: every change to a file logs its inode, so a file written or
   changed recently has a copy with its extent list from before the
   deletion. Freed inodes that still hold extent records (older kernels)
   are used directly.

The journal is a ring (by default 10 MiB to 2 GiB, depending on the volume
size) and is overwritten as the volume is used, so **a deleted file is only
recoverable while a copy of its inode is still in the log**: on a busy
volume minutes to hours of activity, on a volume left alone after the
deletion much longer. Unmounting does not erase it. Logs over 512 MiB are
not read for this.

Rating: **Partial** when a block map was found and no listed file uses
those blocks now (XFS may still have reused the space for metadata or for
files created after the deletion, which the rating cannot rule out, so not
`Good`); **Poor** when some blocks are in use by other files, or only the
name is left (listed as `unknown`, not extracted). A deleted file whose name
was not found is listed as `/deleted-unnamed/#INODE`; one whose folder is
gone too as `/deleted-unnamed/dir #FOLDER-INODE/name`. On volumes whose
inode numbers need more than 32 bits, a name found in directory free space
carries only the low 32 bits of the inode number, and the listing says so.

## How it was tested

Tests (`crates/diskfs/tests/xfs_*.rs`) build volumes with xfsprogs used as
a black box (`mkfs.xfs -p` from a generated tree) and check that every
listed file extracts byte-identically to its source and every source file
is listed:

- v5 with default options; v5 with a 3,000-entry node directory and a file
  with an extent B+tree (checked with `xfs_db`); v5 with 1 KiB blocks and
  8 KiB directory blocks; v4 without CRCs and without ftype. Many files,
  Unicode names, a deep tree, sparse and empty files, short and long
  symlinks.
- The primary superblock destroyed, and with it the AG 0 free space header
  (secondary copy found by its position and by scanning); an unreadable
  directory block (its files reappear under `/lost+found-recovered` with
  intact data); unrescued file data (exact bad byte ranges); an unrescued
  inode (`unknown`).
- Fuzzing: garbage with a superblock magic, metadata blocks with flipped
  bits, hostile log records, truncated and partly unrescued volumes, each
  analysed on a watchdog thread (no panic, no hang).
- Through the Linux kernel (`tests/xfs-kernel-fixture.sh`, loop-mounted
  image file, needs sudo; run with `DS_XFS_KERNEL_FIXTURE=DIR`): files
  copied in, a folder of 20 files deleted entirely, a nested folder tree
  removed with `rm -r` and 3 files deleted from a large folder; all 27 come
  back with their names (the deleted folders listed as folders), exact
  sizes and byte-identical data.
- A 64 GiB XFS partition on a USB SSD written by Linux: 301 files
  byte-identical; a folder of 31 files deleted with `rm -r` came back with
  its name and every file byte-identical (74 s for the whole analysis with
  deleted files over USB).

Oracle versions: xfsprogs 6.18 (`xfs_db`, `xfs_logprint` to check
structures), Linux 7.0 (Ubuntu).

## Sources

Written from "XFS Algorithms & Data Structures" (3rd edition, kernel.org
xfs-documentation): superblocks, allocation groups, inode and free space
B+trees, the on-disk inode, data extents, directories, symbolic links,
timestamps and the journaling log. No XFS implementation was read (see
[PROVENANCE.md](../PROVENANCE.md)).
