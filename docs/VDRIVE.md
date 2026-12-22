<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Virtual drives

drivesalvage can put a disc image in a **virtual optical drive** that the whole
system sees as a real one (`/dev/srN` and `/dev/sgN`), or expose the files of
an image's data track without any kernel module. Typical uses:

- Open an image with a program that only works with drives (a player, a
  ripper, an installer, a file manager).
- Work on a **recovered** disc: a `.dsr` project mounts as the disc it was,
  with the sectors that could not be recovered failing as they did on the
  original.
- **Replay damage** captured from a failing disc, to test or tune recovery
  settings without wearing the disc or the drive.

A virtual drive identifies itself honestly: product `VIRTUAL OPTICAL`, vendor
`DRVSALV` (changeable with `--vendor`), serial `DSVDnnnn`. It does nothing to
hide from programs that refuse virtual drives, and it replays only evidence
that was captured (see [Replay](#replaying-captured-damage)).

## Requirements

- Linux with the **vhba** kernel module, which CDEmu also uses (`vhba-dkms` on
  Debian and Ubuntu, `vhba-module` on Arch and Fedora): `sudo modprobe vhba`.
- Read/write access to `/dev/vhba_ctl`. Distributions grant it to the `cdemu`
  group or to the logged-in user (a udev ACL). Check with
  `ls -l /dev/vhba_ctl` and `getfacl /dev/vhba_ctl`.
- Read access to the new `/dev/srN`, usually through the `cdrom` group, for
  programs that use the drive.
- For data mounts only: `fuse3` (the `fusermount3` helper) and `udisks2`.

## Quick start

```sh
drivesalvage vdrive mount disc.cue            # → Drive 0: /dev/sr1 and /dev/sg2
drivesalvage vdrive list
drivesalvage vdrive eject 0                   # open the tray (the disc stays on it)
drivesalvage vdrive load 0                    # close it again
drivesalvage vdrive load 0 other.iso          # change the disc
drivesalvage vdrive unmount 0                 # remove the drive
```

`vdrive mount` accepts every image format drivesalvage reads (ISO, BIN/CUE,
CloneCD CCD/IMG/SUB, a bare BIN, and the formats added later: CHD, MDS/MDF,
NRG, ...) and `.dsr` project directories. Every command prints a summary, or
JSON with `--json`.

### Options of `vdrive mount`

| Option | Meaning |
|---|---|
| `--replay STORE\|MAPFILE` | Replay captured damage (below). |
| `--sample rotate\|N\|seed:S` | Which captured read a re-read returns (sample stores). |
| `--media cd\|cdr\|dvd\|bd` | The medium type; chosen from the image by default (a single-track 2048-byte image larger than an 80-minute CD, 360,000 sectors, is a DVD-ROM; past a dual-layer DVD, 4,173,824 sectors, a BD-ROM). |
| `--no-replay` | For a `.dsr` project: present the resolved image as is, best guesses included. |
| `--drive N` | The drive number (0-31); the lowest free one by default. |
| `--vendor V` | INQUIRY vendor, 1-8 printable characters (default `DRVSALV`). |
| `--dvd-copyright css\|cprm\|none\|0xNN` | DVD-ROM only: the copy-protection system type READ DISC STRUCTURE format 01h reports (MMC-6 6.22; default none). Only the byte is reported; there is nothing to decrypt. |
| `--serial S` | Unit serial number (default `DSVD` + drive number). |
| `--foreground` | Serve the drive from this process until Ctrl-C instead of the daemon (for scripts and tests; with `--json` one line is printed when the drive is ready). |
| `--recorder MEDIA` | A writable recorder with a blank disc instead of an image (below). |
| `--save BASE` | Where a recorder keeps the burned disc (below); `--force` replaces earlier saves. |

### Writable recorders

`vdrive mount --recorder MEDIA [--save BASE]` attaches the writable virtual
recorder (`crates/vdrive/src/recorder`) instead of an image: a
`DSTEST VIRTUAL RECORDER` holding a blank disc. MEDIA is one of `cd-r`,
`cd-rw`, `dvd-r`, `dvd-r-dl`, `dvd-rw`, `dvd+r`, `dvd+r-dl`, `dvd+rw`,
`dvd-ram`, `bd-r` and `bd-re`. Any burner can write to its `/dev/srN`:
`drivesalvage burn`, wodim, cdrdao, growisofs or xorriso. The vendor is
always `DSTEST`, so udev keeps it off the desktop.

The disc lives in memory, so keep test images small. With `--save BASE` it
is written out when the tray opens (by the host, `eject`, or `vdrive
eject`), when the disc is changed and when the drive stops, if anything
changed since the last save:

- `BASE.json`: media, sessions, tracks, finalized or not, catalog, ISRCs
  and decoded CD-TEXT;
- `BASE.iso`: the user data of the data blocks from LBA 0, as a sparse file;
- for a CD, `BASE.cue` and `BASE.bin`: raw sectors with the tracks, pregaps,
  catalog, ISRCs, CD-TEXT titles and `REM SESSION` lines. `vdrive mount
  BASE.cue` serves the burned disc read-only again.

`mount` refuses a BASE whose files exist unless `--force` is given. `vdrive
load N --recorder MEDIA [--save OTHER]` saves the old disc and puts a new
blank disc in. A recorder brought back by the daemon at login starts with a
blank disc, and its earlier save is kept until something is written.

`DRIVESALVAGE_VDRIVE_TRACE=1` in the environment of the process that serves
the drive (`--foreground`, or the daemon) logs every command to stderr with
its status and sense. [BURN.md](BURN.md#through-the-kernel-with-other-burners-as-oracles)
describes the burn test matrix (`scripts/vtest/burntest.sh`).

## The vdrive daemon

Drives live in a small per-user daemon, `drivesalvage vdrive daemon`. The first
`vdrive mount` starts it if it is not running (log:
`$XDG_STATE_HOME/drivesalvage/vdrive-daemon.log`, usually
`~/.local/state/drivesalvage/`). It listens on
`$XDG_RUNTIME_DIR/drivesalvage/vdrive.sock` (only you can connect) and keeps
the list of drives and data views in
`$XDG_STATE_HOME/drivesalvage/vdrive-state.json`, so the same drives come back
the next time it starts.

To have them come back at every login, install the systemd user unit
`packaging/systemd/user/drivesalvage-vdrive.service` (packages put it in
`/usr/lib/systemd/user/`) and enable it for yourself:

```sh
systemctl --user enable --now drivesalvage-vdrive.service
```

`drivesalvage vdrive daemon --stop` (or stopping the unit) removes the drives
from the system but keeps them in the list; `vdrive unmount N` (or `--all`)
removes them from the list too. A drive whose image cannot be opened at start
(say, it is on a disk that is not attached yet) is listed as NOT RUNNING with
the reason, and tried again at the next start.

### Eject, tray and disc changes

`vdrive eject N` presses the drive's eject button. When a program holds the
disc (the kernel locks the tray while the device is open), the drive sends the
system an eject request, as a real drive does, and the button is pressed again
for a few seconds; udev usually answers by ejecting. A mounted disc is not
ejected or unmounted unless you pass `--force`: unmount the file system first.
Ejecting from the system side (`eject /dev/sr1`, the file manager) works as on
a real drive.

## Replaying captured damage

`--replay` makes the drive answer with what was captured from a real disc,
through the kernel, so every program sees real read errors with real sense
data:

- A **ddrescue mapfile** (or `optical merge`'s map): every sector in a block
  not marked finished (`+`) fails with MEDIUM ERROR, UNRECOVERED READ ERROR.
  Positions are byte offsets in the image's first data file.
- A **sample store** (`optical read --store`, or a project's
  `observations/log-NNNN.dsm`): failed reads fail with their captured sense
  (medium, hardware or illegal-request errors); raw reads return the captured
  2352-byte sector with its C2 error pointers. Sectors read several times
  return the captured reads in turn (`--sample rotate`, the default), always
  the same one (`--sample N`), or a seeded random choice (`--sample seed:S`).
- A **`.dsr` project** replays its current resolution's mapfile unless
  `--no-replay`: unrecovered sectors fail. A project of 2048-byte sectors is
  served from its resolved image directly; a raw CD project is exported once to
  BIN/CUE under `~/.cache/drivesalvage/vdrive/` (delete that directory to
  reclaim the space; a newer merge exports afresh).

Replay is faithful only. It never invents errors, has no protection-specific
behaviour, does not imitate a particular drive, and does not reproduce timing.

Limits of the kernel interface: when a multi-sector read fails part-way, a
real drive may transfer the sectors before the bad one; vhba can return either
data or sense, so the whole command fails and the reader retries smaller
reads. Reads through the page cache (`dd` without `iflag=direct`, `cp`, a
mounted file system) fail in units of the kernel's page cache folio (up to
64 KiB here), not single sectors; recovery tools should use direct I/O
(`ddrescue -d`) or SG_IO (`drivesalvage optical read`).

## Data mounts without vhba

```sh
drivesalvage vdrive data-mount disc.ccd       # FUSE view + loop device + mount
drivesalvage vdrive data-mount disc.cue --track 2 --no-attach
drivesalvage vdrive data-unmount 0
```

`data-mount` exposes the 2048-byte user data of one data track (the first by
default) as a read-only file,
`$XDG_RUNTIME_DIR/drivesalvage/data/N/NAME-trackNN.iso`, served by the daemon
through FUSE. Then it asks udisks2 to set up a read-only loop device over that
file and mount it, the same way the file manager mounts a disc image. Any
format and `.dsr` project works, with the same `--replay` options: an
unreadable sector makes the read fail with EIO (never zeros), so file copies
from a damaged image report the files that are damaged.

polkit allows udisks2 loop devices and mounts only for the **active local
session**. From SSH or a service the request is refused, and drivesalvage says
so; the view stays available, and you can attach it from the desktop session,
or as root:

```sh
drivesalvage vdrive data-mount disc.cue --no-attach --allow-root
sudo losetup -r -f --show /run/user/1000/drivesalvage/data/0/disc-track01.iso
sudo mount -o ro /dev/loopN /mnt
```

`--allow-root` lets root open the FUSE file, which needs `user_allow_other` in
`/etc/fuse.conf`. Alternatively run `sudo drivesalvage vdrive data-mount ...
--no-attach --foreground` (root's own view, under `/run/user/0` or
`/tmp/drivesalvage-0`).

A data track recorded in Mode 2 Form 2 (Video CD video, some photo discs) has
no 2048-byte user data; such sectors fail. Use a virtual drive (`vdrive
mount`) for those discs.

## Troubleshooting

| Message | What to do |
|---|---|
| `/dev/vhba_ctl does not exist` | Install vhba (`vhba-dkms`) and `sudo modprobe vhba`. |
| `no permission to open /dev/vhba_ctl` | Join the group that owns it (`cdemu` on many systems) or ask your administrator; log out and in. |
| `the kernel made no block device` | `sudo modprobe sr_mod`. |
| `drive N's disc is mounted at ...` | Unmount it, or `--force`. |
| `udisks refused ...` | Run from the desktop session, or see the root route above. |
| A data view directory says "Transport endpoint is not connected" | The process serving it was killed; `fusermount3 -u DIR` (the daemon also clears it at the next start). |

CDEmu uses the same kernel module; both can run at once (each drive is its own
SCSI target on the vhba host).
