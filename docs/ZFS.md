<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# ZFS pools that will not import

`drivesalvage zfs` reads ZFS pools from images (or, when asked, block
devices) of their member disks, without the ZFS kernel module and without
`zpool import`. It is meant for the pools ZFS itself gives up on: labels
wiped or damaged, members missing, the newest transaction group corrupt,
a pool that was destroyed, datasets that were destroyed. It never writes
to a member and never calls `zpool` or `zfs`.

```
drivesalvage zfs info       disk1.img disk2.img disk3.img
drivesalvage zfs datasets   disk*.img --history
drivesalvage zfs ls         disk*.img --dataset tank/home
drivesalvage zfs extract    disk*.img --dataset tank/home -o /mnt/rescue
```

## Members

Give every member you have, in any order: images rescued with
`drivesalvage image` or GNU ddrescue, of the whole disk or of the ZFS
partition. A whole-disk image with a partition table is opened at its ZFS
partitions. Members are matched by the GUIDs in their labels, so file names
do not matter. When `IMAGE.map` (or `IMAGE.mapfile`) is next to an image,
the bytes it marks as not rescued are never used as data: those blocks are
read from another copy, rebuilt from parity, or reported as damaged.

Block devices are refused unless `--allow-device` is given; they are then
opened read-only. Rescue a failing disk to an image first
([RECOVERY.md](RECOVERY.md)); read from the image.

## What it reads

| | Supported |
|---|---|
| Vdevs | single disks and files, mirrors, RAID-Z1, -Z2, -Z3, several top-level vdevs |
| Missing members | mirrors: any but one; RAID-Z*n*: up to *n* per RAID-Z vdev, rebuilt from parity |
| Bad sectors | blocks with a wrong checksum are re-read from the other copies (ditto copies, mirror sides) and, on RAID-Z, rebuilt column by column until the checksum fits |
| Checksums | fletcher2, fletcher4, SHA-256, SHA-512/256, BLAKE3 are verified; Skein and Edon-R are read but reported as unverified |
| Compression | LZJB, LZ4, gzip-1..9, ZLE, zstd (all levels), embedded blocks |
| Objects | the MOS, datasets, snapshots, clones, large dnodes, indirect trees, micro and fat ZAPs, gang blocks |
| File systems | ZPL (all versions, system attributes and the old znode layout): files, folders, symlinks, hard links, sparse files, modification times, extended attribute names; files waiting in the delete queue (`--deleted`) |
| Volumes (zvols) | checked block by block and copied out as one sparse image file, `POOL_VOLUME.img` |
| Encrypted datasets | listed as encrypted; never decrypted, no keys are asked for |

Not supported, and reported as such: dRAID, RAID-Z expansion and removed
devices (indirect vdevs). Extended attribute values are not copied, only
their names listed.

## Recovery workflow

1. **Look.** `zfs info` shows the pool, its state (also *destroyed* or
   *exported*), the vdev tree with the members present and missing, and the
   txg in use. `zfs labels` and `zfs uberblocks` show each label and each
   uberblock with whether its checksum is valid.
2. **List.** `zfs datasets` lists file systems, volumes and snapshots.
   `zfs ls --dataset D` lists the files of one, each with its state:

   | State | Meaning |
   |---|---|
   | intact | every block was read and its checksum verified |
   | damaged | some blocks could not be read; the byte ranges are listed |
   | unknown | the file's own metadata could not be read |
   | unchecked | `--quick`: data not read |

3. **Copy out.** `zfs extract -o DIR` copies intact files. With
   `--include-damaged` damaged files are copied too: unreadable blocks hold
   zeros and `NAME.damage.json` next to the file lists the byte ranges.
   Nothing is overwritten unless `--force`.

### When the newest state is broken

The reader starts at the newest uberblock whose object set reads, falling
back to older ones (a *rewind*, said in the output). `--txg N` picks a
specific older txg; `zfs uberblocks` lists the txgs still on disk.

### Destroyed pools and datasets

A destroyed pool is read like any other: its labels say *destroyed*, its
data stays until overwritten. For a destroyed dataset,
`zfs datasets --history` reads every older uberblock and lists datasets
that existed in older txgs and are gone now, with the txg to use:

```
drivesalvage zfs datasets disk.img --history
drivesalvage zfs extract  disk.img --txg 45 --dataset tank/old -o out
```

Each label keeps the uberblocks of the last 32 to 128 transactions
(depending on the sector size), and freed blocks are soon reused, so stop
writing to the pool first.

### Deleted files

`zfs ls --deleted` adds files that were deleted while still open (the
delete queue). `zfs ls --history` reads the dataset at every older txg
still on disk and lists the files that are gone now, each with the newest
txg that has it and whether its blocks still read with good checksums:

```
drivesalvage zfs ls      disk.img --dataset tank/home --history
drivesalvage zfs extract disk.img --dataset tank/home --txg 1234 --path /docs/report.odt -o out
```

Snapshots keep deleted files whole: `zfs datasets` lists them, and
`--snapshot S` reads one.

### When no label is left

With all four labels gone, `zfs scan` searches the members for object sets:
old copies of the MOS (each one a pool state) and file systems. Use what it
finds with `--mos-at MEMBER:OFFSET` (for `datasets`, `ls`, `extract`) or
`--objset-at MEMBER:OFFSET` (`ls`, `extract` of one file system). Without
labels the vdev layout is unknown, so scanning works for single-disk pools
(`--assume-single`) and the single members of mirrors.

## In `disk` and the app

`drivesalvage disk parts` and `disk info` recognize ZFS members (whole
disks and partitions, by their labels, whatever the partition type) and
show the pool name and state, pointing to these commands. `disk files`
does not read ZFS itself.

## Sources

Written from the public *ZFS On-Disk Specification* (Sun Microsystems,
2006), the OpenZFS documentation and man pages, public RAID-Z articles, and
black-box tests against OpenZFS 2.4; no OpenZFS source was read
([PROVENANCE.md](PROVENANCE.md)).
