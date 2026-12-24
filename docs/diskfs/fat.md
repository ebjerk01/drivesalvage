<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# FAT, exFAT and partition tables

drivesalvage reads FAT12, FAT16, FAT32 and exFAT volumes and the MBR and GPT
partition tables from a rescued disk image, read-only. See
[DISKFS.md](../DISKFS.md) for the commands and what the file states mean; this
page says what the readers do with damaged and deleted data, and where their
limits are.

## Partition tables

- **MBR**: the four primary entries; extended partitions (types 05, 0F, 85)
  are followed through their chain of extended boot records to the logical
  partitions (numbered from 5). A chain that loops or runs past 128 entries
  is cut off with a warning. Sizes are counted in 512-byte sectors.
- **GPT** (UEFI specification, chapter 5): the header and the partition
  entries with both CRC32 checks, on 512- and 4096-byte sectors. When the
  primary header or its entries are unreadable or fail their check, the
  backup header (at the location the primary names, else the last sector of
  the image) is used, with a warning. A protective MBR (type EE) leads to
  the GPT; a GPT without a valid protective MBR is still read.
- **No table**: a memory card formatted as one volume (a file system boot
  sector at byte 0) is shown as the whole disk.
- Each partition is checked: which file system is in it, whether it runs
  past the end of the image or overlaps another one.
- Partition type names come from the public lists of MBR type bytes and GPT
  type GUIDs.

### Searching for lost partitions

`--search` (and the app, when nothing else is found) looks for volumes the
table does not list or after the table was wiped: every 512 bytes in the
first MiB, then at every MiB and every cylinder boundary (63 × 255 × 512
bytes) for FAT, exFAT and NTFS boot sectors, the superblocks of ext
(+1024), XFS (+0), btrfs (+64 KiB), F2FS and EROFS (+1024), the HFS+/HFSX
volume header (+1024) and the APFS container superblock. The size of each
found volume comes from its own boot sector or superblock, so the search
continues right after it.
A FAT32 volume whose first sector is gone is found by its backup boot
sector (sector 6), and an exFAT volume by its backup boot region (sector
12). Every hit is checked by actually reading the file system, and areas
inside volumes already found are skipped, so a file that happens to contain
a boot sector does not show up as a partition. Found volumes are marked
"found by search" and can be read and copied out with `--offset`.

## FAT12, FAT16, FAT32

Following Microsoft's *FAT32 File System Specification* (fatgen103, v1.03)
and ECMA-107:

- The boot sector (BPB) is checked: sector size 512–4096, cluster size a
  power of two, a sane number of FATs and FAT size, the media byte. The FAT
  type comes from the number of clusters, as the specification says.
- **FAT32 backup boot sector**: when sector 0 is unreadable or not a valid
  boot sector, the copy in sector 6 is used (and said so).
- **FSInfo** is read; its free-cluster count is reported, never trusted.
- **Both FAT copies**: where a sector of the first FAT was not rescued, the
  same sector of the second FAT is used; sectors where the copies disagree
  are counted and reported. A link that is free in the active FAT but part
  of a chain in the other copy (the active copy overwritten, typically with
  zeros) is taken from the other copy; such links are counted and reported
  as a warning. A cluster chain that loops, or two files that
  claim the same cluster (a cross-link), are cut and reported; the files are
  marked damaged.
- **Long file names** (VFAT): the name parts are checked against the short
  name's checksum; a mismatched or orphaned part is ignored and the short
  name is used. Short names are decoded as code page 437, with the Windows
  NT lower-case flags.
- Times: modification time (2-second resolution, local time without a zone).
- A file whose FAT entries lie in unrescued FAT sectors in both copies is
  assumed to continue in consecutive clusters; such files are noted.

### Deleted files

A deleted entry starts with 0xE5. Its long name (when its parts are still
there and their checksum matches) gives the file its whole name back;
without one, the first character of the short name is lost and shown as
`_` (`_MG_0010.JPG`).

FAT clears a deleted file's cluster chain, so the reader assumes the file's
clusters were consecutive from its first cluster: true for files written in
one go on a card that was not full, wrong for fragmented files. The rating:

- **good**: every assumed cluster is free and not used by a live file;
- **partial**: its first cluster is free, but some of the others are in
  use again;
- **poor**: the first cluster is in use by another file (the space was
  written over).

On FAT32, Windows clears the high half of the first cluster number of a
deleted entry; the reader also tries the low half alone. Deleted folders
are read the same way, and the deleted files in them are listed.

### Lost clusters

Clusters the FAT marks as used that no readable folder reaches (because a
folder was not rescued, or after a crash) are collected into the made-up
folder `LOST.DIR`: chains that look like folders (they start with `.` and
`..`) become `LOST.DIR/DIR0001` with their files and subfolders; the other
chains become `LOST.DIR/FILE0001.CHK` (as `chkdsk` would name them). If the
volume has its own `LOST.DIR`, the made-up one is `LOST.DIR.1`.

## exFAT

Following Microsoft's *exFAT file system specification* (2019):

- The **main boot region** (boot sector, extended boot sectors, OEM
  parameters, checksum sector) with its checksum; when it is unreadable or
  fails the check, the **backup boot region** (sectors 12–23).
- The **allocation bitmap** and the **up-case table** (its checksum is
  checked).
- **Directory entry sets** (file, stream extension, file name entries) with
  their set checksum; a set that fails it is reported and its file marked.
  Names are UTF-16. Times include the UTC offset when recorded.
- Files with the *NoFatChain* flag are contiguous and read without the
  FAT; other files follow the FAT. Bytes past the *valid data length* read
  as zeros, as the specification says.
- Unreachable allocated clusters go to `LOST.DIR` as on FAT.

### Deleted files

A deleted exFAT entry set has the *in use* bit of its entries cleared but
keeps the whole name, the size and the first cluster. A deleted
*NoFatChain* file is contiguous by definition. Otherwise the FAT chain is
used when it is still intact; when it was cleared the file is assumed to be
contiguous. The allocation bitmap says whether each cluster has been used
again: all free is **good**, some reused or a guessed layout is
**partial**, the first cluster reused is **poor**.

## Not supported

- TexFAT (transaction-safe exFAT) volumes are read through their active
  FAT; TexFAT's transaction features and vendor extension entries are not
  interpreted.
- Fragmented deleted FAT files come back wrong after the first fragment
  (the FAT no longer records where the next one is); they are rated
  partial at best when other files' clusters are in the way.
- A lost exFAT folder that spans several clusters is read from its first
  cluster only.
- MBR tables on disks with 4096-byte logical sectors are read as if their
  sectors were 512 bytes (GPT handles both).
- Hybrid MBR/GPT disks are read as GPT.

## How it was tested

- Unit tests on volumes built from the specifications (crates/diskfs/src/fat,
  exfat, partition): every FAT type with long and Unicode names, a 20-level
  deep tree, fragmented files, deleted files and folders (byte-identical when
  not overwritten, partial or poor when they are), the first FAT unreadable
  (read through the second), the copies disagreeing, a FAT32 boot sector zeroed
  or unrescued (backup used), unreadable folders (lost clusters in
  `LOST.DIR`), loops and cross-links; exFAT with the main boot region gone,
  valid data length, deleted files with and without their chain; MBR with
  logical partitions and a looping chain, GPT with its primary header gone,
  a wiped table found by searching. Every reader is fuzzed with mutated and
  random volumes (no panic, hang or unbounded allocation).
- A black-box oracle script, `crates/diskfs/tests/oracle.sh`, builds volumes
  with the real tools (mkfs.fat and mtools, mkfs.exfat and the Linux exfat
  driver on a loop device of an image file, sfdisk, sgdisk), damages them
  (zeroed boot sectors, an unreadable first FAT through a mapfile, a wiped
  table, overwritten deleted files) and compares what `drivesalvage disk`
  lists and extracts with what was written: 26 checks, all passing with
  dosfstools 4.2, mtools 4.0.49, exfatprogs 1.3.2, Linux 7.0 exfat,
  util-linux sfdisk 2.41.3 and gdisk 1.0.10. Only the tools' behaviour was
  used, never their code.

## Sources

- Microsoft, *Microsoft Extensible Firmware Initiative FAT32 File System
  Specification*, version 1.03 (fatgen103), 2000.
- ECMA-107, *Volume and File Structure of Disk Cartridges for Information
  Interchange*, 2nd edition, 1995.
- Microsoft, *exFAT file system specification*, 2019 (learn.microsoft.com).
- UEFI Forum, *Unified Extensible Firmware Interface Specification* 2.10,
  chapter 5 (GUID Partition Table).
- Public descriptions of the MBR and extended boot records and of partition
  type bytes (Wikipedia *Master boot record*, *Extended boot record*,
  *Partition type*) and GPT type GUIDs (Wikipedia *GUID Partition Table*).
- The manual pages of mkfs.fat, mtools, mkfs.exfat, sfdisk and sgdisk, for
  the oracle script.
