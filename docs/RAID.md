<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Multi-disk volumes: md RAID, LVM2 and hardware RAID

`drivesalvage raid` puts the disks of a software RAID, an LVM volume group or
a hardware RAID back together **virtually**: it reads the member disks (or
their rescued images) and gives you the volume they formed, without mdadm,
without LVM and without writing anything. Members that are missing, stale or
have unreadable areas are rebuilt from parity or another copy where the
level allows, and every byte that cannot be had is reported, so `disk files`
shows exactly which files it damages.

| What | Read |
|---|---|
| Linux md superblocks | 0.90, 1.0, 1.1, 1.2 |
| md levels | linear, RAID 0, 1, 4, 5, 6, 10 |
| RAID-5/6 parity rotations | left/right symmetric/asymmetric, parity-first, parity-last, and the RAID-6 `-6` variants (Q on the last member) |
| RAID-10 | near (n2, n3...), far (f2...), offset (o2...) |
| Rebuilt from redundancy | RAID-1/10: any copy; RAID-4/5: one member per row; RAID-6: two per row |
| LVM2 | PV labels, text metadata, older metadata copies; linear, striped, mirror, zero and error LVs |
| Listed, not read | LVM snapshots, thin volumes and pools, cache, VDO and RAID LVs; md DDF/IMSM container metadata; md RAID-6 DDF rotations; RAID-0 over members of different sizes beyond the first zone |
| Without metadata | `raid guess`: level, rotation, chunk size, member order and data offset |

## Members

A member is an image file (a rescue made with `drivesalvage image` or GNU
ddrescue; its mapfile `IMAGE.map` beside it is used), or a block device when
you pass `--allow-device-members`. A failing disk should be imaged first:
working on images keeps the disks from being read again and again.

The members' partitions are looked at too: an md member or LVM PV inside
partition 2 of a whole-disk image is found without giving an offset. LVM on
md (and md arrays inside partitions) is found in one go.

## Commands

```
drivesalvage raid examine disk0.img disk1.img disk2.img disk3.img
```

Shows the md superblocks and LVM labels on each member and partition, the
arrays they form (level, layout, chunk, which member sits in which slot,
missing and stale members, whether the data can be rebuilt) and the LVM
volume groups with their logical volumes.

```
drivesalvage raid assemble disk*.img --volume array.dsvol
drivesalvage disk files array.dsvol
drivesalvage disk extract array.dsvol -o recovered/
```

`--volume` writes a small text file, a *volume file*, that names the members
and how to put them together. `disk parts`, `disk files`, `disk extract` and
`disk info` open it like an image and read the volume through the members:
nothing is copied. Use `-o OUT.img` instead to write the whole volume as an
image; bytes that cannot be read or rebuilt are zeros there and listed as bad
in `OUT.img.map`, a ddrescue mapfile that `disk` reads next to the image.

Which volume:

- by default, the md array the members' superblocks describe (`--array NAME`
  picks one when the members hold several);
- `--layout SPEC` assembles by hand (see below), for arrays without metadata
  or with metadata you do not trust;
- `--lv VG/LV` opens an LVM logical volume (on the members, their partitions
  or the md array they form).

### Stale members

md counts events. A member with fewer events than the newest missed writes
(it dropped out of the array earlier): it is **left out**, and its slot is
rebuilt from parity, as md would do. `--include-stale` uses it anyway (when
the others are worse off). A member that was being rebuilt when the array
stopped holds valid data only up to the rebuild point; past it, its bytes are
rebuilt from the other members.

### LVM metadata history

LVM keeps its metadata as text in a ring buffer at the start of each PV, and
older versions usually survive there. `raid lvm --history` lists every copy
(sequence number, time, and the command that wrote it):

```
drivesalvage raid lvm pv0.img pv1.img --history
  metadata copies on the PVs:
    seqno   13  2026-12-23 00:28 UTC  Write from lvremove ... dstestvg/gone.
    seqno   12  2026-12-23 00:28 UTC  Write from lvcreate ... -n gone ...
```

`--seqno 12` reads the volume group as that copy described it, so an LV that
was removed (or shrunk) later can be read back, as long as its extents were
not reused or discarded. Note: lvm2 issues discards (TRIM) when it frees
extents on devices that support them, unless `issue_discards = 0`; on SSDs the
data of a removed LV is then gone, and drivesalvage reads zeros there.

### Hardware RAID and lost metadata: `raid guess`

```
drivesalvage raid guess d0.img d1.img d2.img d3.img
drivesalvage raid guess d0.img d1.img d2.img --disks 4     # one member lost
```

1. The start of each member (`--scan`, 256 MiB by default) is searched for
   structures that say where they belong: ext2/3/4 superblock copies (their
   group number), NTFS MFT records (their record number), NTFS and FAT boot
   sectors (the partition start), GPT headers (their own sector), MBRs and
   btrfs superblocks.
2. Blocks at the same offset on all members are compared: all equal means
   mirroring; an XOR of zero means single parity with every member present;
   a block equal on two members and zero on the others is a data block and
   its parity (the only data in its row), which tells where parity sits.
3. Every level, parity rotation, chunk size (4 KiB to 1 MiB), data offset
   and member order is tried: a layout scores by how many structures land
   where they belong, and loses for structures that would sit on parity.
4. The best layouts are assembled and checked: a partition table, a file
   system the probes recognise, ext superblock copies where the primary
   predicts them, a run of NTFS MFT records in sequence, for RAID-6 the
   Q syndrome, and how many files and folders the file system reader finds
   (a wrong order breaks directories and MFT records; at most 48 MiB is
   read per candidate).

Layouts the evidence cannot tell apart get the same score, and the report
says how many share it; try them with `raid assemble --layout ... --volume`
and `disk files`. Narrow the search with `--level raid5`, `--chunk 64k`,
`--offset 1m`. Members with no file system structures in the scanned area
(an empty or encrypted volume) cannot be ordered this way.

## Layout text (`--layout`)

Tokens separated by `:`, in any order:

| Token | Meaning |
|---|---|
| `linear`, `raid0`, `raid1`, `raid4`, `raid5`, `raid6`, `raid10` | level |
| `ls`, `la`, `rs`, `ra`, `parity-first`, `parity-last` (or mdadm's long names) | RAID-5/6 parity rotation (default `ls`) |
| `q-last` (or a `-6` name such as `left-symmetric-6`) | RAID-6 with Q always on the last member |
| `n2`, `f2`, `o2` | RAID-10 copies (default `n2`) |
| `chunk=SIZE` | chunk (default 512k) |
| `offset=SIZE` | where the data starts on each member |
| `size=SIZE` | bytes of each member the array uses (default: all) |
| `order=I,J,...` | which member (numbered from 0 as given on the command line) sits in each slot; `-` for a missing member |

SIZE is bytes or has a suffix `s` (512-byte sectors), `k`, `m`, `g`.
Example: `raid5:ls:chunk=64k:offset=1m:order=2,0,-,1` is a four-member
RAID-5 whose second slot is missing.

## Volume files

```
# drivesalvage volume 1
member = disk0.img
member = /dev/disk/by-id/ata-...    # with allow-devices = yes
raid = auto                         # or: raid = raid5:ls:chunk=64k:order=0,1,2
lv = vg0/home                       # optional
seqno = 41                          # optional: an older LVM metadata copy
include-stale = no
allow-devices = yes
```

Relative member paths are taken from the volume file's folder.

## Output

Every command has `--json`. `assemble -o` reports progress
(`--progress text|jsonl|none`), stops cleanly on Ctrl-C (the partial image is
removed), never replaces an existing file without `--force` and never writes
to a member. It exits 1 when some bytes could not be read or rebuilt.

## How it was tested

- Generated members for every level, rotation and RAID-10 layout, whole and
  with every combination of one and two members missing, and with mapfile
  holes on several members: what can be rebuilt is byte-identical, and every
  byte that is not is listed as bad.
- `scripts/raid-oracle.sh`: mdadm builds arrays on loop devices (superblocks
  0.90 to 1.2; RAID-0/1/4/5/6/10 and linear; every RAID-5/6 rotation and the
  `-6` variants; RAID-10 n2/f2/o2/n3), random data is written through the
  kernel's md driver, and `raid assemble` must give back the same bytes from
  the member files: whole, without one member, and (RAID-6) without two.
- LVM2 volume groups made with lvm2 2.03: linear and striped LVs read back
  byte-identical; an LV removed with `lvremove` read back from the older
  metadata copy.
- `raid guess` on mdadm arrays whose superblocks were then zeroed (RAID-5
  left-symmetric 512K with ext4, RAID-5 left-asymmetric 128K with NTFS,
  RAID-6 right-asymmetric 64K over five members with ext4; ~7,000 files
  each), members given shuffled, whole and with one member left out: the
  right level, rotation, chunk, data offset and order came first in all six;
  the files read through the degraded RAID-6 guess were byte-identical.
  Nearly empty file systems give little to go on (many layouts tie).
- End to end: md RAID-5 over three image files and a real SSD partition,
  LVM on it, ext4 in an LV; `disk extract` of the volume file gives every
  file byte-identical, also with a member missing; with a member missing and
  a mapfile hole on another, the files in the lost rows are reported damaged.

## Sources

The md(4), mdadm(8), lvm(8), pvcreate(8) and vgcfgbackup(8) man pages, the
kernel's Documentation/admin-guide/md.rst, the Linux RAID wiki page "RAID
superblock formats", H. Peter Anvin's "The mathematics of RAID-6", and our
own observations of arrays and volume groups made by mdadm and lvm2 (black
box). No mdadm, LVM2 or kernel source code was read.
