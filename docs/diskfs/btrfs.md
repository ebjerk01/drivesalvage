<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# btrfs

drivesalvage reads btrfs volumes from a rescued image (with its GNU ddrescue
mapfile, if the disk had bad areas). It lists every file of every subvolume
and snapshot with where its bytes are and whether each byte was rescued,
copies files out (damaged ones with zero-filled holes and a `.damage.json`
sidecar), and brings back deleted files from the older tree blocks btrfs
leaves behind. It only reads: the image is never changed.

The reader is `drivesalvage_diskfs::btrfs` (`probe`, `analyze`,
`analyze_devices`), used through `analyze_volume` by the `drivesalvage disk`
command and the app; see [DISKFS.md](../DISKFS.md) for the commands.

## What is supported

| Area | Support |
|---|---|
| Superblock | the newest valid of the three copies (64 KiB, 64 MiB, 256 GiB); `metadata_uuid` |
| Checksums | crc32c, xxhash64, sha256, blake2b-256: every tree block, every superblock copy, and the data checksums of compressed extents (all data with `verify_data`) |
| Layout | sector sizes up to 64 KiB, node sizes 4 KiB to 64 KiB; chunk profiles single, DUP, RAID0, RAID1, RAID1C3/C4, RAID10; mixed block groups |
| Trees | chunk tree (and the system chunk array), root tree, file trees of the top level, subvolumes and snapshots, checksum tree; the four backup roots when the newest root is damaged |
| Files | inline, regular and preallocated (read as zeros) extents, holes (`NO_HOLES` too), shared (reflinked and snapshotted) extents, zlib, LZO and zstd compression |
| Directories | every directory by its index items; hard links (one entry per name, `INODE_REF` and `INODE_EXTREF`) |
| Other entries | symlinks (target shown), devices, FIFOs and sockets (listed, not extracted) |
| Metadata | label, UUID, generation, sector and node size, profiles, device count, feature list, subvolume names, IDs and read-only flag, nanosecond timestamps |

Subvolumes and snapshots appear under the folder that names them, like a
mounted volume. A subvolume no folder names (its parent folder was deleted,
or its name is in a damaged block) is listed under
`/subvolumes-unlinked/<id>`. Files whose folder cannot be read are listed
under `/lost+found-recovered/#INODE`.

Not read: RAID5 and RAID6 chunks (reported, files there are `unknown`),
the `extent-tree-v2` and `raid-stripe-tree` features (the volume is refused
with a clear message), the log tree of fsync'd writes not yet committed
(reported; the last seconds of changes may be missing), encrypted files
(none in mainline btrfs today; drivesalvage does not decrypt anything).
Compressed data is decompressed in memory when the volume is read, up to
256 MiB into a file and 1 GiB per volume; compressed data past those limits
is reported as not readable (the file is `damaged`, with a note saying why).
Uncompressed data has no limit.

## Several devices

A btrfs volume can span devices. `analyze_devices` takes the images of the
other members; data with a copy on any given member is read from the copy
whose bytes were rescued. With RAID1 or RAID10 one member alone lists every
file. When members are missing, the listing says how many, and files whose
only copy is on a missing member are `unknown`. The `disk` command reads one
image at a time.

## Damage

- **Superblock**: an unreadable or invalid primary superblock falls back to
  the copies at 64 MiB and 256 GiB (the listing says which was used).
- **Tree blocks**: each block is checked (checksum, its own address, the
  volume UUID, its generation). A bad block is read from its other copy
  (DUP, RAID1, RAID10); if every copy is bad, the files it described are
  `unknown` or listed under `/lost+found-recovered`, and the rest of the
  tree is still read.
- **Root tree and chunk tree**: when the newest copy is damaged, the trees
  of the backup roots (the last four transactions) are used instead, newest
  first.
- **File data**: bytes in unrescued areas are reported per file (exact byte
  ranges) and zero-filled on extraction. When the data has two copies, the
  rescued one is used. A compressed extent with unrescued bytes cannot be
  decompressed: the bytes it holds are reported as bad. Data checksums
  catch silent corruption (a copy that reads but holds the wrong bytes):
  the other copy is tried, then the bytes are reported as damaged.

## Deleted files

btrfs never overwrites a tree block in place: every change writes new
blocks and frees the old ones, which stay on disk until the space is reused.
With deleted files requested, drivesalvage looks for files that are no
longer in the live trees:

1. in the trees of the four backup roots (the last few transactions),
   including subvolumes deleted since;
2. in every old file-tree leaf still in the metadata chunks (up to 16 GiB
   of metadata is scanned);
3. inodes with no names left in the live tree (deleted while open, or a
   crash during the deletion).

The newest copy of each file wins. Names and folders come from its inode
references; when the folder is gone too, from older copies of the folder,
else the file is listed under `/deleted-unnamed/#INODE`. Rating:

- **Good**: no live file uses its data extents, and compressed extents
  match their checksums: very likely intact.
- **Partial**: some of its extents are used by live files now.
- **Poor**: all of them are, or the copy found has no data.

btrfs reuses freed metadata and data space quickly on a busy volume, so the
chance of recovery drops with every write after the deletion; a volume left
alone after a deletion usually still has the files. A `Good` file's space
may still have been reused for metadata, which this rating cannot see.

## How it was tested

Tests (`crates/diskfs/tests/btrfs_*.rs`) build volumes with btrfs-progs as
a black box (`mkfs.btrfs --rootdir` with a subvolume, from a generated tree)
and check that every listed file extracts byte-identically to its source and
every source file is listed:

- uncompressed, zlib, LZO and zstd volumes (many small files, Unicode names,
  a deep tree, sparse and empty files, inline files, fast and long symlinks,
  a subvolume);
- the primary superblock destroyed; the newest root tree destroyed (backup
  root used); one metadata copy (DUP) bad; a file-tree leaf lost in both
  copies; DUP data with the first copy unrescued; single data unrescued
  (exact bad byte ranges); silent data corruption caught by checksums;
- fuzzing: garbage with a valid superblock, mutated, truncated and partly
  unrescued real volumes on a watchdog thread (no panic, no hang);
- through the Linux kernel (`tests/btrfs-kernel-fixture.sh`, loop-mounted
  image files, needs sudo; run with `DS_BTRFS_KERNEL_FIXTURE=DIR`): files
  written with zstd compression, committed and deleted come back `Good` and
  byte-identical with their names; a two-device RAID1 volume reads from
  either member alone and from both.
- A 64 GiB btrfs partition on a USB SSD written by Linux (zstd, a
  subvolume and a read-only snapshot): 602 files byte-identical, and a
  folder of 31 deleted files came back byte-identical with their names.

Oracle versions: btrfs-progs 6.17 (`btrfs inspect-internal dump-tree` and
`dump-super` to check structures), Linux 7.0 (Ubuntu).

## Sources

Written from the btrfs documentation ("On-disk Format", "dev-btrfs-design",
"Compression", "Checksumming" and `mkfs.btrfs(8)` in btrfs-progs'
`Documentation/`), the archived btrfs wiki page "Data Structures" and the
Linux kernel's LZO stream format description (`Documentation/staging/lzo.rst`).
Decompression uses `miniz_oxide` (zlib) and `ruzstd` (zstd); LZO is our own.
No btrfs implementation was read (see [PROVENANCE.md](../PROVENANCE.md)).
