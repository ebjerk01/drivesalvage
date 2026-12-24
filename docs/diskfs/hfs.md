<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# HFS and HFS+

drivesalvage reads Mac OS Standard (HFS) and Mac OS Extended (HFS+, and
its case-sensitive variant HFSX) volumes from a rescued disk image (with its
GNU ddrescue mapfile, if the disk had bad areas): Mac disks and external
drives formatted before APFS, Time Machine disks, old iPods. It lists every
file with whether each byte was rescued and copies files out (damaged ones
with zero-filled holes and a `.damage.json` sidecar). It only reads.

The reader is the one drivesalvage uses for Mac CDs (`drivesalvage_discfs::hfs`,
see [DISCFS.md](../DISCFS.md)); `drivesalvage_diskfs::hfs` recognises the
volume at the start of a partition (GPT "Apple HFS+", MBR type 0xAF, or an
Apple partition map on a whole old Mac disk) and assesses its files against
the mapfile. It is used through `analyze_volume` by the `drivesalvage disk`
command and the app; see [DISKFS.md](../DISKFS.md).

## What is supported

| Area | Support |
|---|---|
| Formats | HFS, HFS+, HFSX (case-sensitive), HFS+ inside an HFS wrapper, journaled HFS+ |
| Partitioning | GPT and MBR (through the disk's partition table), Apple partition maps |
| Files | data forks with extents overflow records; resource forks as AppleDouble `._name` files beside their file |
| Other entries | symlinks (target shown), hard links (each name listed with the file's data), folder and file dates |
| Metadata | volume name, block size and counts, file and folder counts, creation and modification dates, journal flag, case sensitivity |

Hidden from the listing: the HFS+ private folders (hard-link and
directory-link storage) and the journal files.

Not read: the journal (a journaled volume is read as its last checkpoint
left it; the listing says so), compressed files (`decmpfs`, which macOS
uses for system and application files: they appear empty, and their
compressed data, when kept in the resource fork, in the `._name` file),
extended attributes, FileVault 1 images and encrypted volumes (not decrypted).
**Deleted files are not searched for**: HFS+ removes a file's catalog
record and rebalances the B-tree, so nothing in the file system describes
the file any more. Carving the free space (the Salvage page, PhotoRec) may
still find its contents.

## Damage

- **Volume header**: the alternate copy near the end of the volume is used
  when the primary (byte 1024) is unreadable or invalid. A volume whose
  primary header was wiped is still found (whole disk or partition) by its
  alternate header 1024 bytes before the end of the disk or partition.
- **Catalog and extents B-trees**: every leaf is found both by descent from
  the root and along the leaf chain, so one unreadable index node loses
  nothing. An unreadable leaf becomes a lost area in the folders whose
  records it may have held. When the catalog's header node is unreadable,
  the catalog is rebuilt by scanning for leaf nodes (entries marked
  `reconstructed`).
- **File data**: bytes in unrescued areas are reported per file (exact byte
  ranges) and zero-filled on extraction.

## How it was tested

`crates/diskfs/tests/hfs_*.rs`, besides the discfs reader's own tests
(volumes from `hformat`/`hcopy`, `mkfs.hfsplus`, `xorriso`, damaged
headers and nodes):

- through the Linux kernel (`tests/hfs-kernel-fixture.sh`, loop-mounted
  image files, needs sudo; run with `DS_HFS_KERNEL_FIXTURE=DIR`): HFS+,
  HFSX, journaled HFS+ and HFS volumes with 200 files, Unicode names, a deep
  tree, a 3 MB file, a symlink and a hard link: every file byte-identical;
  unrescued data reported with its exact byte range;
- fuzzing: garbage with HFS, HFS+ and Apple partition map signatures, and
  mutated, truncated and partly unrescued volumes on a watchdog thread;
- a 64 GiB HFS+ partition on a USB SSD written by Linux: 301 files
  (405 MB) byte-identical;
- disk images made by macOS (`tests/hfs_apm.rs` builds the layout: an
  Apple partition map in 2048-byte blocks): three public application and
  font DMGs (zlib-compressed UDZO) list 3, 235 and 106 files, every one
  byte-identical with 7-Zip's extraction, and the same symlinks.

Oracle versions: hfsprogs 540.1 (`mkfs.hfsplus`, `mkfs.hfs`), Linux 7.0
(Ubuntu) hfs and hfsplus drivers.

## Sources

Apple Technical Note TN1150 "HFS Plus Volume Format", Inside Macintosh:
Files and Devices; see the discfs reader's provenance in
[PROVENANCE.md](../PROVENANCE.md).
