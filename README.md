<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage

**Back up your discs and get your files back from failing drives, safely and
with free software.**

Old photo CDs that no longer open, a scratched DVD, a hard disk that clicks,
an SSD or USB stick that is dying: drivesalvage copies what can still be read,
comes back for the damaged parts later, and tells you exactly which files are
intact. It works on CDs, DVDs and Blu-ray discs, hard disks, SSDs and USB
sticks, and even DV camcorder tapes over FireWire. You can use it from a
friendly desktop app, `drivesalvage-gui`, or from the command line,
`drivesalvage`, on Linux.

> **Status: 1.0.0-rc3, the third release candidate.** New to it? Start with the
> [handbook](docs/HANDBOOK.md). What changed: [CHANGELOG.md](CHANGELOG.md).
> Plans: [docs/ROADMAP.md](docs/ROADMAP.md).

### Our safety promise

- **drivesalvage only reads.** Out of the box it cannot write to, format or
  burn any drive: every command it can send is on a fixed list, and the
  default policy allows reads only.
- **Writing is always your explicit choice.** Burning a disc or writing an
  image to a USB stick needs its own option and a confirmation that names the
  exact device.
- **Your originals stay untouched.** It never overwrites an existing file
  unless you ask for it, and it refuses to save a rescue onto the disk it is
  rescuing.

Details: [docs/SAFETY.md](docs/SAFETY.md). Found a way around any of this?
Please tell us privately; see [SECURITY.md](SECURITY.md).

## Screenshots

The desktop app ([GUI](docs/GUI.md)) has a page for each job: disc backup,
audio CD, disc library, disk rescue, files, diagnose, images, salvage, file
backup, create image, burn, error correction, virtual drives and tape
capture, plus the drives, the work log and settings. These are rendered
with demo data by the app's own screenshot mode
(`drivesalvage-gui --screenshot DIR --size 1280x800`).

![Disc backup, ready to start: two virtual drives, the disc's details and the backup settings](docs/screenshots/backup-idle.png)

![Disc backup while reading: the live sector map, failed sectors waiting for a retry and the work log](docs/screenshots/backup-reading.png)

![The light theme: a finished backup with damage, the file list and the next steps](docs/screenshots/backup-light.png)

## Features

- **Disc backup** of CDs, DVDs and Blu-ray discs into `.dsr` recovery projects that
  keep every read, resume after an interruption and retry only what failed, over
  several passes and several drives ([RECOVERY](docs/RECOVERY.md)).
- **Batch disc archiving**: insert disc after disc; each is identified, skipped
  when already archived, backed up, verified, extracted and catalogued; damaged
  discs go on a retry list. Search, duplicates and an offline HTML index
  ([ARCHIVE](docs/ARCHIVE.md)).
- **Files out of a backup**: intact and damaged files with exact byte ranges for
  ISO 9660/Joliet/Rock Ridge, UDF, HFS/HFS+, multi-session and XA discs; extraction,
  reconstruction of damaged directories, and salvage of partial photos and media
  ([DISCFS](docs/DISCFS.md), [SALVAGE](docs/SALVAGE.md)).
- **Disk rescue** with a built-in engine that follows GNU ddrescue's algorithm and
  mapfile format, safety pre-checks, reconnect handling and case logs; a drive
  that stops answering is reported instead of hanging the job ([STALLS](docs/STALLS.md)).
  SCSI disks and tapes too ([SCSI](docs/SCSI.md)).
- **Files from disks and images**: partitions, FAT, exFAT, NTFS, ext, btrfs, XFS,
  HFS+ and APFS, with every file rated intact, damaged or lost
  ([DISKFS](docs/DISKFS.md)); qcow2, VMDK, VDI and E01 images; md RAID and LVM
  ([RAID](docs/RAID.md)); read-only ZFS pool recovery ([ZFS](docs/ZFS.md));
  Android partitions and images ([ANDROID](docs/ANDROID.md)).
- **Encrypted volumes with your own key**: LUKS1/LUKS2, VeraCrypt/TrueCrypt and
  BitLocker, opened read-only with the password, key file or recovery key you
  give it, so a damaged encrypted disk can be rescued and browsed like any
  other ([ENCRYPTED](docs/ENCRYPTED.md)). No guessing, no cracking.
- **Acronis True Image backups** without Acronis: `.tibx` disk images (every version, split, AES with your password) and `.tib` file backups, damage reported ([ACRONIS](docs/ACRONIS.md)).
- **File backups**: versioned, deduplicating, verifiable backups of folders
  with parity, retention and systemd timers ([FBACKUP](docs/FBACKUP.md)).
- **Damaged archives and media**: tar, cpio, zip, compressed streams and
  NTBackup/Backup Exec (MTF) tapes and `.bkf` files unpacked as far as they
  go ([UNPACK](docs/UNPACK.md)); MP4/MOV, WAV/AIFF, MPEG-TS and AVI
  repaired ([SALVAGE](docs/SALVAGE.md)).
- **Floppy disks from flux images** (SCP, KryoFlux, HFE, G64; IMD and TD0):
  IBM PC, Amiga, Apple II, Commodore 1541 and Macintosh ([FLOPPY](docs/FLOPPY.md)).
- **Disc images**: inspect, verify, convert and hash CUE/BIN, ISO, CloneCD, CHD,
  MDS/MDF, NRG, CDI and DMG/VHD/VHDX/ISZ containers; redump-style DAT matching;
  ISO/UDF mastering ([FORMATS](docs/FORMATS.md), [VERIFY](docs/VERIFY.md)).
- **Error-correction data** (Reed-Solomon) for archives, including augmented discs
  and dvdisaster RS01/RS03 files ([ECC](docs/ECC.md)).
- **Secure audio CD ripping** with offsets, test & copy, AccurateRip, CD-TEXT and
  FLAC ([AUDIO](docs/AUDIO.md)).
- **Virtual optical drives** (vhba) and read-only data mounts ([VDRIVE](docs/VDRIVE.md)).
- **Burning** CD/DVD/BD and **writing images to USB sticks**, off by default and
  behind an explicit confirmation ([BURN](docs/BURN.md), [WRITE-IMAGE](docs/WRITE-IMAGE.md)).
- **Diagnosis** of drives against a community database ([DIAGNOSE](docs/DIAGNOSE.md)).
- **Desktop app** `drivesalvage-gui` (Slint) for every job above: shown as
  **Drivesalvage** in the app grid, one page per job, keyboard operation
  throughout, dark or light ([the handbook](docs/HANDBOOK.md),
  [GUI](docs/GUI.md) for developers).

## Installing

On Ubuntu 26.04 or Debian 13, install the Debian package:

```sh
sudo apt install ./drivesalvage_1.0.0.rc3-1_amd64.deb
```

To check the download first, put `SHA256SUMS` from the release next to it and run
`sha256sum -c SHA256SUMS`. The rc3 `SHA256SUMS` lists the file as
`drivesalvage_1.0.0~rc3-1_amd64.deb`; compare its hash by eye with the output of
`sha256sum drivesalvage_1.0.0.rc3-1_amd64.deb`.

Releases after rc3 are built by GitHub Actions from the release tag
([release.yml](.github/workflows/release.yml)) and carry a signed build
provenance attestation. With the [GitHub CLI](https://cli.github.com/), check
that the package was built there, from that tag (the release notes give the
exact command; `VERSION` is e.g. `1.0.0-rc4`):

```sh
sha256sum -c SHA256SUMS
gh attestation verify drivesalvage_*.deb --repo ebjerk01/drivesalvage \
  --signer-workflow ebjerk01/drivesalvage/.github/workflows/release.yml \
  --source-ref refs/tags/vVERSION --deny-self-hosted-runners
```

It installs the command-line tool `drivesalvage`, the desktop app `drivesalvage-gui`
with its desktop entry, a small drive-state helper started through polkit, man pages
(`man drivesalvage`, `man drivesalvage-gui`), shell completions, udev rules that give the desktop user access to optical drives (never
to other disks), and an optional systemd user unit for virtual drives. Optional
backends are suggested: `vhba-dkms`, `gddrescue`, `testdisk`, `dvdisaster`. See
[the handbook](docs/HANDBOOK.md#2-installing).

Upgrading from 1.0.0-rc1 or rc2: those had a GTK app whose menu entry had the
same name. If **Drivesalvage** in the app menu does nothing after the upgrade,
log out and back in once (GNOME keeps the old entry until then), or start
`drivesalvage-gui` from a terminal. Settings, the job index, work logs, the
library and timers carry over unchanged.

To build the package yourself (needs `cargo install cargo-deb`, `python3`,
`dpkg-dev`; for the checks `lintian`, `desktop-file-utils`, `appstream`):

```sh
scripts/release.sh                      # dist/drivesalvage_*.deb and SHA256SUMS
scripts/release-container-test.sh dist/drivesalvage_*.deb   # podman install test
```

Official packages are built by the release workflow on GitHub, which runs
`scripts/release-in-container.sh` (podman or docker; it runs
`scripts/release.sh` in a pinned Debian 13 image, so the package needs only
glibc 2.41 and installs on Debian 13 and Ubuntu 26.04). The same script builds
them locally; test them on both:
`scripts/release-container-test.sh DEB docker.io/library/debian:trixie`.
How a release is cut: [CONTRIBUTING.md](CONTRIBUTING.md#releases).

## Why

Open tools already cover parts of the job:
- GNU ddrescue and OpenSuperClone image failing disks.
- TestDisk, PhotoRec and Sleuth Kit work on the images.
- A few single-controller projects revive one SSD family each.

Only commercial lab tools cover SSD *controllers* in general: talking to a drive that
is stuck in ROM mode, reading its system area, and rebuilding its translation layer.
drivesalvage aims to be the open framework for that part. It provides one transport
layer, one plug-in per controller family and a shared database of controllers and
failure states. It also connects to the existing open tools rather than replacing
them.

## Principles

- **Read-only first.** Every command sent to a device is in a compile-time
  allow-list, and the default policy permits reads only. Writing (burning, writing
  an image to a USB stick) needs explicit options and a confirmation naming the
  target. See [docs/SAFETY.md](docs/SAFETY.md).
- **Clean room.** The code is written from public standards, published papers, our own
  observations of our own hardware, and written specs. It contains no vendor code,
  firmware, loaders or keys. Other tools are used only as black boxes to compare
  results, never as a source. See [docs/CLEANROOM.md](docs/CLEANROOM.md).
  Sources and oracles per component: [docs/PROVENANCE.md](docs/PROVENANCE.md).
- **Bring your own firmware.** The project will never host or ship vendor firmware.
- **No encryption bypass.** Encrypted volumes open only with a key the user
  supplies, one try per key: no password lists, brute force or key recovery.
  No features to defeat SED/Opal or ATA security.

## Building

```sh
cargo build --release
./target/release/drivesalvage --help
```

Minimum versions:

- **Rust 1.93** or later (the workspace's `rust-version`; CI checks it); **Rust
  1.96** for the desktop app `drivesalvage-gui` (Slint and its dependencies need it).
- The desktop app needs the fontconfig development files (`libfontconfig-dev`,
  `pkg-config`); at run time it also loads the
  Wayland or X11 client libraries, xkbcommon, fontconfig and OpenGL (or falls
  back to a software renderer) from the system.
- **Linux**: the tool relies on SG_IO and the NVMe passthrough ioctls.

The tool targets Linux first. See [docs/GUI.md](docs/GUI.md) for the desktop app. `drivesalvage --version` shows the git commit when the
build sets `DRIVESALVAGE_GIT_COMMIT` (as `scripts/release.sh` does).

## Usage

```sh
# Drive identity and SMART/logs (read-only, allow-listed commands; needs root)
drivesalvage identify /dev/sdX --json
drivesalvage logs /dev/nvme0

# GNU ddrescue mapfiles: totals, error clusters, heat map; validation
drivesalvage map stats disk.map --buckets 128 --gap 0x100000
drivesalvage map check disk.map

# Imaging plan and safety pre-checks only (nothing is read or written)
drivesalvage image /dev/sdX /mnt/other/disk.img /mnt/other/disk.map --dry-run \
    --case-log /mnt/other/case.jsonl

# Image with the native engine; Ctrl-C saves the mapfile, rerun to resume.
# A block-device source needs --allow-device-source.
drivesalvage image disk-copy.img rescued.img --map rescued.map \
    --case-log case.jsonl

# Offline NAND pipeline: try it on a synthetic dump
drivesalvage nand synth --seed 7 -o demo
drivesalvage nand reconstruct demo/dump.raw demo/dump.meta -o demo/out.img \
    --descramble static-estimate
```

`image` refuses a plan when an output may be on the source drive, including when
the disk behind an output's filesystem cannot be resolved (ZFS, btrfs);
`--allow-unverified-placement` downgrades that to a warning recorded in the case log.
The native engine follows GNU ddrescue's documented algorithm and mapfile format, so
either tool can resume the other's mapfile; `--engine ddrescue` runs GNU ddrescue
instead.
`nand reconstruct` never overwrites an existing file. See `drivesalvage --help`.

## Legal

drivesalvage is a recovery tool. It does not decrypt or remove copy protection
(CSS, AACS, BD+, CPRM), contains no keys, does not bypass drive passwords or
encryption, and never ships vendor firmware. Encrypted volumes (LUKS,
VeraCrypt/TrueCrypt, BitLocker) are opened only with the password or key their
owner gives it; it never guesses, cracks or recovers keys. Protection-related data on a disc
is only reported, and the few grey-area features (for example raw reads on
drives running community firmware) are opt-in and off by default. Use it on
discs and drives you own or are allowed to recover.

## Contributing

Contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md) (building,
`scripts/check.sh`, the DCO sign-off and the clean-room declaration) and our
[Code of Conduct](CODE_OF_CONDUCT.md).

## Licence

The source code is GPL-3.0-or-later. See [LICENSE](LICENSE). The desktop
app `drivesalvage-gui` as distributed is GPL-3.0-only, because it links the
Slint toolkit, which it uses under Slint's GPL-3.0-only option
([GUI.md](docs/GUI.md#licence)). The project follows the
[REUSE](https://reuse.software/) specification; the licences of the Rust crates
built into the programs are listed in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
