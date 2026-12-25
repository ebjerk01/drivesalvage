<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Files from rescued disks and memory cards

After a rescue (`drivesalvage image`, the app's **Disk rescue** page, or GNU
ddrescue) you have an image of the disk and a map of what could be read.
drivesalvage reads the partitions and file systems in that image itself,
read-only, without mounting anything: it lists every file with whether its
data was rescued, copies files out, and finds deleted files that can still
come back.

| File system | Where you find it | Details |
|---|---|---|
| FAT12, FAT16, FAT32 | memory cards, USB sticks, cameras, small disks | [diskfs/fat.md](diskfs/fat.md) |
| exFAT | SDXC cards (64 GB and up), newer USB sticks | [diskfs/fat.md](diskfs/fat.md) |
| NTFS | Windows disks | [diskfs/ntfs.md](diskfs/ntfs.md) |
| ext2, ext3, ext4 | Linux disks | [diskfs/ext.md](diskfs/ext.md) |
| F2FS, EROFS | Android phones and tablets (userdata, system, vendor) | [ANDROID.md](ANDROID.md) |
| ZFS | NAS and server disks (pool members) | recognized here; read with `drivesalvage zfs` ([ZFS.md](ZFS.md)) |
| btrfs | Linux disks (Fedora, openSUSE, Synology and other NAS boxes) | [diskfs/btrfs.md](diskfs/btrfs.md) |
| XFS | Linux servers (RHEL), NAS boxes | [diskfs/xfs.md](diskfs/xfs.md) |
| HFS, HFS+ | Mac disks and external drives from before APFS, Time Machine, iPods | [diskfs/hfs.md](diskfs/hfs.md) |
| APFS | Mac disks and external drives since macOS 10.13 (encryption detected, not decrypted) | [diskfs/apfs.md](diskfs/apfs.md) |

Partition tables: MBR (with extended and logical partitions), GPT (with its
backup at the end of the disk), and disks without a table (a memory card
formatted as one volume). When the table is wiped or damaged, a search finds
the volumes by their boot sectors and superblocks
([diskfs/fat.md](diskfs/fat.md#partition-tables)).

Which file system a volume holds: the readers are tried in the order of the
table above, first by their primary structure only (boot sector, primary
superblock, volume header), then by backup copies. A disk reformatted
without TRIM often still holds backups of the old file system inside the
new one (an ext4 backup superblock at 128 MiB under a new XFS, say); the new
file system's valid primary structure wins.

Images: raw images (`.img`, `.dd`), and VHD, VHDX, DMG or ISZ containers.
The image and the map are only read, never written.

## What each file's state means

| State | Meaning | Copied out |
|---|---|---|
| **intact** | every byte of the file was rescued | yes |
| **damaged** | some bytes were not rescued; the listing says how many and where | with `--include-damaged` (the app always): holes filled with zeros, a `NAME.damage.json` next to it lists them |
| **unknown** (*lost* in the app) | the file's own record was not rescued, so where its data is, is unknown | no |
| deleted, **good** | deleted, but none of its space was used again: very likely comes back whole | with `--deleted`, into `_deleted/`, with a `NAME.recovery.json` |
| deleted, **partial** | deleted; part of its space was used again, or its layout had to be guessed (a deleted FAT file's clusters are assumed to be consecutive) | the same; parts may be wrong |
| deleted, **poor** | deleted, and its space holds other data now | no |

Files and folders whose folder is lost are put into a folder the reader
makes up: `LOST.DIR` on FAT and exFAT (folders as `DIR0001`, loose chains as
`FILE0001.CHK`), `lost+found-recovered` and `deleted-unnamed` on ext, btrfs and XFS
(`subvolumes-unlinked` for btrfs subvolumes no folder names), and
the same idea on NTFS. These folders are not on the disk; the app shows them
greyed with their own icon.

## In the desktop app

The **Files** page: choose the image (its map is found next to it), then
**Read Files**. After a rescue, **Browse the Files** on the Disk rescue page
opens it there directly. The page shows one line in plain words ("7 photos
intact, 4 other files intact, 1 damaged, 1 deleted file can probably be
recovered"), then the files as a tree per partition with their state.
**Show deleted files** adds the deleted ones, the search box finds files by
name, and selecting a photo shows a preview. Select files or folders (Ctrl
or Shift for more) and **Copy Selected…**, or **Copy Everything…**, into a
new or empty folder. Reading and copying run as jobs with a work log.

## On the command line

```sh
# What is on the disk? Partitions, file systems, totals in plain words.
drivesalvage disk info rescue.img

# The partition table; --search also looks for lost partitions.
drivesalvage disk parts rescue.img --search

# Every file with its state; --deleted adds the deleted ones.
drivesalvage disk files rescue.img --deleted

# Copy the files of partition 1 out: intact ones, damaged ones with zeros in
# the holes, and the deleted ones that can still come back.
drivesalvage disk extract rescue.img -o recovered --partition 1 --include-damaged --deleted

# Only one folder.
drivesalvage disk extract rescue.img -o photos --path /DCIM
```

The map next to the image (`rescue.img.map` or `rescue.map`) is used without
being named; `--map FILE` chooses another, `--no-map` none (then every byte
counts as rescued). Several volumes are copied to `DIR/partition-N/`.
`extract` never overwrites a file unless `--force` is given. Every command
has `--json`; `extract` reports progress with `--progress jsonl` and stops
cleanly on Ctrl-C. `drivesalvage disk --help` lists every option.

## Limits

- Encrypted volumes (BitLocker, LUKS, VeraCrypt) show up as partitions
  without a known file system; with your key (`--unlock`) they are read
  through a decrypted view ([ENCRYPTED.md](ENCRYPTED.md)).
- Deleted files: only what the file system still records is found. Files
  whose records are gone can only be carved by content (the **Salvage**
  page's PhotoRec option, [SALVAGE.md](SALVAGE.md)).
- ZFS pool members are recognized here but read with `drivesalvage zfs` ([ZFS.md](ZFS.md)).
- Each file system page lists its own limits.

See also: [RECOVERY.md](RECOVERY.md) (rescuing the disk), [HANDBOOK.md](HANDBOOK.md),
[GUI.md](GUI.md).
