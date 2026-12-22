<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# ext2, ext3 and ext4

drivesalvage reads Linux ext2, ext3 and ext4 volumes from a rescued image
(with its GNU ddrescue mapfile, if the disk had bad areas). It lists every
file with where its bytes are and whether each byte was rescued, copies files
out (damaged ones with zero-filled holes and a `.damage.json` sidecar), and
lists the deleted files the file system still has records of. It only reads:
the image is never changed, and a journal that needs replaying is replayed in
memory.

The reader is `drivesalvage_diskfs::ext` (`probe`, `kind`, `analyze`), used
through `analyze_volume` by the `drivesalvage disk` command and the app; see
[DISKFS.md](../DISKFS.md) for the overview and the commands.

## What is supported

| Area | Support |
|---|---|
| Versions | ext2, ext3, ext4 (reported as ext4 when any ext4-only feature is set: extents, 64bit, flex_bg, huge_file, uninit_bg, metadata_csum, inline_data, ...; ext3 when it has a journal; else ext2) |
| Block sizes | 1 KiB to 64 KiB; `bigalloc` clusters |
| Layout | sparse_super, sparse_super2, flex_bg, meta_bg, resize_inode, 32- and 64-byte group descriptors (`64bit`) |
| Files | ext2/3 block maps (direct, indirect, double and triple indirect), ext4 extent trees of any depth, uninitialised extents (read as zeros), holes (sparse files), large and huge files, `inline_data` files and directories |
| Directories | linear and hashed (`dir_index`/htree; read by walking their blocks, which covers both), `filetype`, `large_dir`, names in any byte encoding (shown as UTF-8 where valid) |
| Other entries | fast and slow symlinks (target shown), devices, FIFOs and sockets (listed, not extracted), hard links (one entry per name) |
| Metadata | label, UUID, creation and write times, feature list, journal location and size, nanosecond timestamps and creation time (`crtime`) of large inodes |
| Checksums | with `metadata_csum`: superblock, group descriptors, inodes, extent blocks, directory blocks and bitmaps are checked; a mismatch is reported as a warning and the data is still used. `uninit_bg` descriptor checksums are checked too |
| Journal | an internal jbd2 journal (v2 and v3 checksums, 32/64-bit tags, revocation): replayed in memory when the volume was not cleanly unmounted; searched for older copies of metadata for deleted files |
| Encryption | fscrypt-encrypted files are listed as encrypted (`unknown`); drivesalvage does not decrypt |

Refused with a clear error, files not listed: the `compression` and
`dirdata` incompatible features and any unknown incompatible feature; an
external journal device (it holds no files). A journal on another device is
not read (the listing then reflects the last checkpoint).

## Damage

- **Superblock**: when the primary superblock (byte 1024) is unreadable or
  invalid, the backups mke2fs writes into block groups 1, 3, 5, 7, 9, 25, 27,
  49, ... are tried for every block size; if none of those is valid, every
  1 KiB boundary in the first GiB is searched. The listing says which copy
  was used. A backup's free counts and state may be out of date.
- **Group descriptors**: each descriptor block falls back to the backup
  copies of the table (or, with `meta_bg`, to the copies in the second and
  last group of its meta group). Groups whose descriptor is unreadable in
  every copy are reported; their inodes cannot be found.
- **Inode tables**: an unreadable inode-table block is reported with the
  inode numbers it holds. Files whose inode lies there are listed with
  status `unknown` (their names come from the directory), and are not
  extracted; everything else is unaffected.
- **Directories**: an unreadable directory block is listed as a lost area
  (`<directory block N>`). Files and folders whose names were there are
  still found: the inode tables are scanned for inodes that are in use but
  were not reached from the root, and they are listed under
  `/lost+found-recovered/#INODE` (folders with everything inside them, by
  name). This also covers an unreadable root directory.
- **Extent trees and indirect blocks**: if one is unreadable, the file is
  listed as damaged; the bytes it would have located are reported as bad
  and zero-filled when extracting with damaged files included.
- **File data**: bytes in unrescued areas are reported per file (exact byte
  ranges) and zero-filled on extraction.

## Deleted files

With deleted files requested, drivesalvage lists, under their original path
where it can be found, every deleted file whose inode still says something,
marked `deleted` with a **recovery** rating:

- **Good**: every block of the file is still free, so its data is very
  likely intact.
- **Partial**: some of its blocks are in use by other files now (or the
  allocation bitmap is unreadable, or part of its block list is missing):
  parts of the extracted file may belong to another file.
- **Poor**: all its blocks are reused, or nothing says where its data was;
  only the name (and inode number) remain. Such files are not extracted.

Where a deleted file's information comes from, and its limits, in plain words:

1. **The inode itself.** A deleted inode keeps its type and times, gets a
   deletion time and a link count of zero. Whether it still says where the
   data is depends on *who* deleted it. The Linux kernel erases the block list
   when it frees the blocks: ext2 and ext3 clear the block pointers, ext4
   clears the extent tree and sets the size to zero. Tools that edit the
   volume directly (`debugfs rm`) and old kernels leave it. So on a volume
   used by a current Linux system, **a deleted file on ext2 usually cannot
   be recovered from the file system's records**: only carving the free
   space (PhotoRec, `drivesalvage salvage`) can find its contents.
2. **The journal (ext3, ext4).** Every metadata change goes through the
   journal, which keeps older copies of inode-table blocks until it wraps
   around. If the file was created or changed while the journal was in use,
   the log usually still holds a copy of its inode from before the deletion,
   with the block list intact; drivesalvage uses the newest such copy (and
   older copies of extent-tree and indirect blocks where needed). **A deleted
   file on ext3/ext4 is only recoverable this way while that old inode copy
   is still in the journal**: the journal is small (typically 64-1024 MiB),
   so on a busy volume this is minutes to days of activity; on a volume left
   alone after the deletion, much longer. Unmounting does not erase the log.
   Files written by `mke2fs -d` or other offline tools never passed through
   the journal.
3. **Names.** Current kernels wipe the name and inode number of a deleted
   directory entry. Names are therefore taken, in this order, from the slack
   space of directory blocks (deletions by older kernels and by tools leave
   the old entry inside the previous entry's record length), from older
   copies of directory blocks (and of inline directories) in the journal,
   and from the blocks of deleted directories. A deleted file whose name is
   not found is listed as `/deleted-unnamed/#INODE`; a file in a deleted
   folder whose name is lost as `/deleted-unnamed/#FOLDER-INODE/name`.

Deleted inodes with neither a block list nor a name are only counted
(`deleted_inodes_without_name_or_data`). An inode number that has since been
reused by a new file is not reported as deleted (its older copies describe a
different file). Deleted files are rated against the *current* block bitmap:
a `Good` file whose blocks were overwritten without being allocated (for
example by a tool writing to the raw device) cannot be detected as such.

## How it was tested

Tests (`crates/diskfs/tests/ext_*.rs`) build volumes with e2fsprogs used as
a black box (`mke2fs -d` from a generated tree; `debugfs` to delete and to
locate inodes and blocks) and check that every listed file extracts
byte-identically to its source and every source file is listed:

- ext4 4 KiB; ext4 1 KiB with 64bit and metadata_csum (depth-2 extent trees
  from a sparse file with 420 data islands); ext3 1 KiB; ext2 1 KiB (a file
  with data past 64 MiB: triple indirect); ext2 without sparse_super;
  ext4 inline_data; ext4 meta_bg without flex_bg; ext4 bigalloc. Many files,
  Unicode names, a 30-level tree, sparse and empty files, fast and slow
  symlinks.
- Deleted with `debugfs rm` on ext2, ext4 and ext4 + metadata_csum: names
  from slack, data `Good` and byte-identical.
- Primary superblock unrescued (mapfile) and zeroed: read from the backup.
- An inode-table block marked bad in a GNU ddrescue mapfile; an unreadable
  directory block (files reappear under `/lost+found-recovered`); an
  unreadable root directory; unrescued file data (exact bad byte ranges);
  a broken inode checksum; an unknown incompatible feature.
- Fuzzing: random garbage with a superblock magic, and 360 mutated,
  truncated or partly unrescued real volumes, each analysed on a watchdog
  thread (no panic, no hang).
- Through the Linux kernel (`tests/ext-kernel-fixture.sh`, loop-mounted
  image files, needs sudo; run with `DS_EXT_KERNEL_FIXTURE=DIR`): files
  written, committed, then deleted with `rm` and `rm -rf` on ext4, ext3
  (1 KiB), ext4 1 KiB 64bit + metadata_csum and ext4 inline_data are all
  recovered from the journal, `Good` and byte-identical, with their names;
  and a volume copied while mounted (journal not yet checkpointed) lists the
  same tree with the same bytes as the same image after `e2fsck -fy`
  replayed its journal.

Oracle versions: e2fsprogs 1.47.2, Linux 7.0 (Ubuntu). Performance: an
8 GiB ext4 volume with 50,000 files is listed in 0.5 s (0.6 s with deleted
files) from a release build.

## Sources

Written from the Linux kernel documentation "ext4 Data Structures and
Algorithms" (<https://docs.kernel.org/filesystems/ext4/>, including the jbd2
journal page) and, for the deleted-file techniques, B. Carrier, *File System
Forensic Analysis* (2005) ch. 14-15 and K. D. Fairbanks, "An analysis of Ext4
for digital forensics" (DFRWS 2012). No file system implementation was read
(see [PROVENANCE.md](../PROVENANCE.md)).
