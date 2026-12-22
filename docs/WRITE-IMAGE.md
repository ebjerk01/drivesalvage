<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Writing images to USB sticks (`write-image`)

`drivesalvage write-image` writes a disk image to a USB stick, a memory card or
another removable disk, then reads it back and compares. Use it for bootable USB
sticks from hybrid ISOs (Linux installers, rescue systems, an image made with
`drivesalvage master --hybrid`) and for raw disk images (`.img`, `.raw`).

It is the only command of drivesalvage that writes to a block device. It is off
by default: without `--write` it only checks and reports.

## Quick start

```console
$ drivesalvage write-image debian.iso --to /dev/sdb
Image:    debian.iso (661651456 bytes)
Target:   /dev/sdb  SanDisk Cruzer Blade, serial 4C530001234567890123, 16.0 GB (16008609792 bytes)
          512-byte logical blocks, removable, USB
Write:    bytes 0..661651456 (661.7 MB); 15.3 GB after it left as they are
Checks:
  ok    image                     regular file, 661651456 bytes
  ok    whole disk                sdb is a whole disk
  ...
Identity to confirm: 4C530001234567890123
Dry run: nothing written. To write: drivesalvage write-image debian.iso --to /dev/sdb --write --confirm '4C530001234567890123'

$ sudo drivesalvage write-image debian.iso --to /dev/sdb --write --confirm '4C530001234567890123'
```

Writing needs write access to the disk node: root, or the `disk` group.

## What it checks first

Every check is printed (and listed in `--json`), and one failure refuses the
write. None of the checks opens the disk.

| Check | Refuses when |
| --- | --- |
| image | the image is not a regular file, is empty or cannot be read. A device is never a source here: image it to a file with `drivesalvage image` first. |
| whole disk | the target is a partition (`/dev/sdb1`: give `/dev/sdb`), an optical drive (`/dev/sr0`: use `burn`), or not backed by hardware (loop, device mapper, MD, zram). |
| writable | the disk is read-only (a write-protect switch, the kernel's `ro` flag). |
| removable or USB | the disk is neither removable nor attached through USB (an internal disk), unless `--allow-fixed-disk` (then a warning). A USB hard disk reports itself as not removable but passes as USB. |
| not mounted | a filesystem on the disk or one of its partitions is mounted. With `--unmount` it is unmounted (with `udisksctl unmount`) after the confirmation, and every check runs again. |
| not swap | the disk or a partition is active swap (`/proc/swaps`). |
| not held | device mapper, LVM, MD RAID or dm-crypt uses the disk (`holders` in sysfs). |
| storage signatures | warning only: the disk carries a ZFS, LVM, MD or swap signature that is not in use now. Its data will be destroyed. |
| not in ZFS | an imported ZFS pool uses the disk or a partition. |
| not a system disk | the disk holds `/`, `/boot`, `/boot/efi`, `/usr`, `/var` or `/home`. When the disk under `/` cannot be determined (ZFS, network or overlay root) this is a warning; the other checks still apply. |
| source is not the target | the image file is stored on the target disk. |
| size | the image does not fit. |

What is written: bytes `0` to the image's length rounded up to the disk's
logical block size (512 or 4096 bytes). The last block is filled with zeros
after the image's end. Nothing after that is written: old data beyond the image
stays on the disk (some partitioning tools may then mention a stale backup GPT
at the end of the disk; that is harmless for booting the image).

## Confirming the target

The identity of the disk is its serial number (from udev, sysfs or the SCSI
Unit Serial Number page), or `MODEL-SIZE` (for example `Flash_Disk-16008609792`)
when it reports none. The dry run prints it together with the vendor, model and
size.

- `--write --confirm IDENTITY` writes without asking, if IDENTITY matches.
- `--write` alone on a terminal asks you to type the identity.
- `--write` without a terminal (scripts, the `--json` and `--progress jsonl`
  modes) refuses unless `--confirm` is given. `--yes` only means "never ask"; it
  still needs `--confirm`.

Right before writing, the disk is opened exclusively (`O_EXCL`: the kernel
refuses while anything mounts or holds it) and its device number and size are
checked against what you confirmed. A different disk that took the same name in
the meantime is refused.

## Writing and verifying

- The image is written in 4 MiB chunks with `O_DIRECT` (no page cache), then
  flushed with `fsync` (the kernel and the disk's own write cache).
- Then the written range is read back with `O_DIRECT` and compared byte for byte
  with the image (the zero padding included). The report gives the number of
  logical blocks that differ and the first differing byte. A stick that reads
  back different is failing or counterfeit (reports a larger size than it has).
- `--no-verify` skips the read-back.

## Stopping

Ctrl-C (or SIGTERM/SIGHUP) stops between two chunks. What was written is flushed
and the report says exactly how far it got, for example:

```
Result:   PARTIAL: stopped after 33554432 of 50332160 bytes (flushed); the disk now holds a partial image and is not bootable; write it again
```

The exit status is then 128 + the signal number (130 for Ctrl-C). A stop
during the verify leaves a complete, flushed image that was not (fully)
verified; the report says so. A second Ctrl-C ends the process at once.

## Output

- Text by default: the plan and checks, progress lines on standard error, and
  the result.
- `--json`: one JSON report at the end (`plan` with `identity` and `checks`,
  `outcome` with `written_bytes`, `flushed`, `stopped`, `verify`, `state`,
  `signal`, `error`).
- `--progress jsonl`: JSON Lines on standard output: `{"type":"progress",...}`
  for the `write`, `flush` and `verify` phases, then `{"type":"result",...}`
  with the same fields as `--json`.

Exit status: 0 when the dry run passed or the image was written, flushed and
verified; 1 on a refusal, an error or a verify mismatch; 2 on a usage error;
128 + N when stopped by signal N.

## Options

| Option | Meaning |
| --- | --- |
| `--to DEVICE` | the whole disk to write (`/dev/sdX`, `/dev/mmcblkN`) |
| `--write` | write; without it, a dry run |
| `--confirm IDENTITY` | the disk's identity from the dry run |
| `--yes` | never prompt (needs `--confirm`) |
| `--allow-fixed-disk` | accept a disk that is neither removable nor on USB (a built-in SD card slot may report itself as fixed) |
| `--unmount` | unmount mounted partitions of the disk (udisks) after the confirmation |
| `--no-verify` | skip the read-back comparison |
| `--progress text\|jsonl\|none` | progress format |
| `--json` | JSON report |

## For the desktop app

The library functions are public in the `drivesalvage` crate:
`write_image::check::check` (plan and checks from a `SystemProbe`),
`write_image::confirm` (the identity), and `write_image::write_checked` (write,
flush and verify with a stop callback and progress events). They apply the same
checks and the same `Policy::WriteDevice` as the command.

## Tested

- Unit tests with a fake system for every check, and the write/verify loop with
  an in-memory disk (padding, a corrupted block, a write error, a stop).
- On Linux 7.0 with `scsi_debug` disks (vendor `DSTEST`, 64 MiB, `removable=1`
  and `removable=0`), 2026-12-22: a hybrid ISO from `drivesalvage master
  --hybrid mbr --boot-efi` and a raw MBR + FAT disk image written and verified;
  `cmp` of the disk against the image, `sfdisk -d` and `blkid` (black-box
  oracles) show the image's partition table and filesystems on the disk; an
  odd-length image padded with zeros only to the next 512-byte block; refusals
  for a too-big image, a missing or wrong `--confirm`, a mounted partition, a
  partition as target and a fixed disk; `--unmount` unmounted a mounted
  partition and wrote; Ctrl-C on a slowed disk (`delay=100`) stopped after
  32 MiB of 48 MiB, flushed, exit 130, the first 32 MiB equal to the image.
- Not yet tried on a real USB stick or memory card reader.
