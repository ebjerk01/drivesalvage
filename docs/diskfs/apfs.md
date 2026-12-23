<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# APFS

drivesalvage reads Apple File System containers from a rescued disk image
(with its GNU ddrescue mapfile, if the disk had bad areas): Mac system disks
and external drives formatted since macOS 10.13. It lists every file of
every volume with whether each byte was rescued and copies files out
(damaged ones with zero-filled holes and a `.damage.json` sidecar). It only
reads, and it never decrypts.

`drivesalvage_diskfs::apfs` recognises a container at the start of a
partition (GPT "Apple APFS" or any partition whose first blocks hold a
container superblock) and is used through `analyze_volume` by the
`drivesalvage disk` command and the app; see [DISKFS.md](../DISKFS.md).

## What is supported

| Area | Support |
|---|---|
| Container | container superblock, checkpoint descriptor area, container object map, every volume |
| Volumes | one volume at the root of the listing; several as top folders named by volume; role, case sensitivity, encryption and sealing, file/folder/symlink counts, UUID and the tool that made it in the details |
| Trees | object maps and file-system trees (virtual and physical, fixed and variable keys, any depth); the file extent tree of sealed volumes |
| Files | data streams from file extent records, sparse files (holes listed as sparse), hard links (each name with the file's data), symlinks (target shown) |
| Names | hashed and plain directory records, case-sensitive and case-insensitive volumes |
| Other | snapshot names (details only); inodes no folder reaches go under `lost+found-recovered/#ID` (marked reconstructed) |

Not read:

- **Encryption**: an encrypted volume (FileVault, or a per-file encrypted
  iOS/T2 volume) is detected and reported; its tree or file data is not
  decrypted, no key or password is tried. Files whose extents are
  encrypted are listed as unknown.
- **Compressed files** (`decmpfs`, used by macOS for system and application
  files) are listed as unknown; their data is not decompressed.
- **Deleted files are not searched for yet**: old copies of file-system tree
  nodes in free space could still describe them. Carving the free space
  (the Salvage page, PhotoRec) may still find their contents.
- Snapshot contents (only the live file system is listed), extended
  attributes other than symlink targets, the second device of a Fusion
  drive (the details say so), the space manager and reaper.

## Damage

- **Container superblock**: block 0 and every copy in the checkpoint
  descriptor area are checked (Fletcher-64); the newest valid checkpoint
  whose container object map loads is used, older ones in turn when it does
  not (with a warning). The superblock is also found when block 0 is
  unreadable.
- **Volume superblocks**: older mappings in the container object map are
  tried when the newest one is unreadable.
- **Trees**: every node is checksummed; an unreadable node is skipped with
  a warning naming how many of the tree's nodes were lost. Files whose
  records were there are missing, listed as unknown (extents lost), or, when
  their folder record was lost, found under `lost+found-recovered/`.
- **File data**: bytes in unrescued areas are reported per file (exact byte
  ranges) and zero-filled on extraction.
- Every count, offset and block number read from the disk is bounds-checked;
  tree walks are limited in depth and node count and never visit a node
  twice.

## How it was tested

`crates/diskfs/tests/apfs_*.rs`:

- a synthetic container writer in the tests (`tests/apfs_common/`, from the
  published format): case-sensitive and case-insensitive volumes with 20 and
  400 files, a two-level file-system tree, a deep folder, sparse files and a
  symlink. Every file reads back byte-identical, and libfsapfs's
  `fsapfsinfo` (a black box) lists every path and the same file sizes, so
  the writer is not only checked against the reader;
- damage: block 0 lost (descriptor copy used), an unreadable tree leaf and
  an unrescued data block (warning, exact damaged byte range, the rest
  intact);
- an empty container made by apfsprogs `mkapfs` (volume name, no entries);
- fuzzing: garbage with valid checksums, mutated containers (resealed so
  the damage gets past the checksum), truncated and partly unrescued
  images, on a watchdog thread.

No container written by macOS was available, and the Linux APFS drivers
are not in the kernel, so nothing was tested against files written by
Apple's own driver. Oracle versions: apfsprogs 0.2.1 (`mkapfs`),
libfsapfs 20240429 (`fsapfsinfo`).

## Sources

Apple, *Apple File System Reference* (2020-06-22). No implementation's
source was read (apfsprogs, libfsapfs, apfs-fuse, the Linux apfs module);
the tools above were used as black boxes only. See
[PROVENANCE.md](../PROVENANCE.md).
