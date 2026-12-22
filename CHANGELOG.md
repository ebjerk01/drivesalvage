<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Changelog

All notable changes to drivesalvage are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Files from rescued disks and memory cards** (`drivesalvage disk parts |
  files | extract | info`, the app's **Files** page): MBR (with logical
  partitions) and GPT (with its backup header) partition tables, a search
  for lost partitions, and read-only FAT12/16/32 and exFAT readers that use
  the rescue map: every file is intact, damaged or lost; deleted files are
  rated good / partial / poor and copied out into `_deleted/`; the second
  FAT, the FAT32 backup boot sector and the exFAT backup boot region are used
  when the first copies are unreadable; unreachable clusters are collected
  into `LOST.DIR`. See docs/DISKFS.md and docs/diskfs/fat.md.
- **Batch disc archiving** (`archive`, docs/ARCHIVE.md): `archive run`
  backs up disc after disc into a library folder: wait for a disc,
  identify it (table of contents, volume descriptor, hash of the first
  MiB), skip or improve one already archived, back it up with a time
  budget, eject, export, extract and verify the files, catalogue them.
  Damaged or unfinished discs go on a "needs another pass" list that
  `archive retry` works through; Ctrl-C stops between steps and a disc
  resumes where it stopped. `list`, `show`, `search` (words, `--type`),
  `duplicates` (by SHA-256), `note`, `rebuild` (an identical catalogue
  from the disc folders) and `export --html` (static, offline, with
  thumbnails) / `--csv`. New crate `drivesalvage-archive`;
  `api::archive_batch` for the app.
- Desktop app: **Disc library** page with "Insert the next disc", the live
  sector map, the batch's queue, an optional sound and notification per
  disc, and the catalogue with search, disc details and notes,
  duplicates, HTML export and rebuild.
- `scripts/vtest/archivetest.sh`: the batch end to end on a virtual drive.
- Archiving with **several drives at once** (`archive run --drive A --drive
  B`, `--drives all [--drive-vendor V]`): a worker per drive, one library,
  lock and catalogue; the same disc in two drives is read once; a damaged
  disc holds up only its drive. Every JSONL line has `drive`.
- Batch **limits**: `--max-discs` (all drives together) and
  `--max-failures N` (default 3: a drive whose discs fail N times in a row
  stops and needs attention, the others go on).
- Batch **presets** kept in the library (`--preset NAME`, `archive preset
  list|show|save|delete`, the app's Preset row).
- **Batch reports** in `LIB/batches/` (JSON, text, HTML): drives used
  (vendor, model, firmware, serial), every disc's outcome, image SHA-256,
  protection check and drive, the software version; `archive batches`,
  `archive batch show`; the app shows the report when a batch ends. A
  stable, versioned `batch_ended` progress event (docs/ARCHIVE.md).
- **Copy-protection check** at intake from standard information only: DVD
  copyright information (READ DISC STRUCTURE format 01h, a new read-only
  allow-list entry, docs/SAFETY.md), an AACS directory on Blu-ray discs.
  Recorded in the disc's record and the batch report; `--protection
  copy|skip`. Nothing is ever decrypted.
- `vdrive mount --dvd-copyright css|cprm|none` (DVD-ROM images): the
  copyright information the virtual drive reports.
- `scripts/vtest/archivemulti.sh`: three virtual drives at once.
- **Alerts** (`alert test | send | storage | events | config`,
  docs/ALERTS.md; the app's Settings → Alerts): disc attention, disc
  archived (with errors), protected disc set aside, drives idle, batch
  completed, storage low and loader problems, as desktop notifications (on
  with a desktop session) and, opt-in, ntfy, a JSON webhook or e-mail (SMTP
  with STARTTLS or TLS). Secrets in an owner-only file, never shown or
  logged. New crates `drivesalvage-notify` and `drivesalvage-net` (the one
  HTTP(S) client: rustls with the system's CA store).
- **Library check** (`archive check`, the Disc library page's **Check
  Library…**): re-hashes archived images and extracted files and reports
  changed, missing and unreadable files; verifies images against their ECC
  data, repairs into a copy (in place only with `--force`) and creates ECC
  data for images without it. `--older-than`, `--sample`, resumable after
  Ctrl-C, the last check kept per disc, `--alert`. A systemd user timer
  (installed, not enabled) runs it weekly.
- **MusicBrainz names** (opt-in; `audio names`, `audio rip --names`, the
  Audio CD page's switch): MusicBrainz disc ID, release choice, "needs a
  name" for unattended runs (`--review`), cover art from the Cover Art
  Archive; one request per second.
- **Robot loader interface** (`loader`, docs/LOADER.md): a simulated loader
  and a JSON contract for external driver programs, with a sample driver.
  No vendor protocol is implemented. New crate `drivesalvage-loader`.

### Changed

- Minimum supported Rust version is 1.93 (what the locked dependencies
  need); CI checks it.
- 7z archives in firmware packages are read with `sevenz-rust2` instead of
  the unmaintained `sevenz-rust`; the desktop app's timestamps use `jiff`
  instead of the unmaintained `chrono`. Job folder names and work-log
  timestamps are unchanged.
- The Mac OS Roman table for HFS names now comes from the WHATWG Encoding
  Standard (BSD-3-Clause); the mapping is the same.

## [1.0.0-rc1] - 2026-12-22

First public release candidate.

### Added

- **Optical disc backup and `.dsr` recovery projects.** `optical identify` and
  multi-pass `optical read` of CDs, DVDs and Blu-ray discs (raw 2352-byte READ CD
  with C2 error pointers, or 2048-byte reads); retries only of the sectors that
  failed; resumable at any time. The native `.dsr` project format keeps every
  read of every drive with its sense data, the per-pass settings, the TOC, a
  per-sector confidence report and a case log (`dsr init|info|import|merge|export|verify|repair`).
  Exports to an image with a ddrescue mapfile, 2048-byte user data, BIN/CUE
  (multi-session included) and CloneCD CCD. `optical merge` for bare sample
  stores; `cd check` classifies raw CD sectors (EDC/ECC).
- **Recovery engine.** Wrong-mode sectors (audio, Form 2, session gaps) are
  recognised instead of counted as damage; opt-in retry strategies
  (`--reverse-retries`, `--vary-retries`, `--retry-budget`, `--fua-retries`);
  OmniDrive raw reads only on identified OmniDrive firmware; opt-in drive read
  speed and retry count (`--allow-drive-state`), always restored.
- **Multi-drive recovery.** `optical recover` reads a disc with several drives
  in turn into one project, retrying only the bad ranges, with a balanced
  per-drive vote in the merge.
- **Disk imaging engine.** `image`: a native, GNU ddrescue-compatible rescue
  (copy, trim, sweep, scrape, retry) driven by a mapfile that is saved
  atomically and can be resumed by drivesalvage or GNU ddrescue;
  `--engine ddrescue`; dry run; safety pre-checks (device gate, ZFS member
  check, output placement, free space); case logs with SMART snapshots;
  `--wait-reconnect` for disks that drop off the bus, `--read-timeout` and
  `--command-timeout` for hanging reads. `map stats` and `map check` for
  mapfiles. `identify` and `logs` read ATA and NVMe identity and SMART data.
- **Disc file systems.** `disc files`, `disc extract`, `disc sessions`: ISO 9660
  with Joliet and Rock Ridge, UDF 1.02-2.60, bridge discs, HFS/HFS+ (Apple
  partition maps, hybrid ISO/HFS discs, resource forks as AppleDouble), CD-ROM XA
  Form 2 files (Video CD, Picture CD), multi-session discs with the files of
  older sessions, and a scan that rebuilds damaged directory structures. Every
  file is reported as intact, damaged (exact byte ranges) or unknown.
- **Salvage of damaged media files.** `disc salvage`: usable rows of damaged
  JPEG (with restart-marker resync), PNG and GIF files, MPEG audio frames and
  MPEG program stream packs, previews, valid partial copies, a JSON report, and
  optional PhotoRec carving.
- **Image formats.** `inspect` and `convert` for CUE/BIN, ISO, CloneCD
  CCD/IMG/SUB, MAME CHD (CD and DVD), Alcohol MDS/MDF and Nero NRG; DiscJuggler
  CDI read; DMG, VHD, VHDX and ISZ containers read. Every lossy conversion step
  is listed; `--repair` fixes raw CD sectors from their own EDC/ECC.
  `redumper import` turns redumper dumps into BIN/CUE.
- **Hashing and DAT verification.** `hash` gives redump-style per-track
  CRC32/MD5/SHA-1 and writes Logiqx DAT files; `verify` matches an image
  against a DAT file.
- **Mastering.** `master` builds ISO 9660 (levels 1-3), Joliet, Rock Ridge,
  UDF 1.02-2.60 and bridge images from a folder, with El Torito BIOS/UEFI boot
  entries, hybrid MBR/GPT tables, BIN/CUE output and reproducible output.
- **Error-correction data.** `ecc create|augment|verify|repair|info`:
  Reed-Solomon sidecar files and ECC-augmented images that fill a medium;
  repair of images and of `.dsr` projects (`dsr repair`); reads dvdisaster RS01
  and RS03 ecc data.
- **Audio CD ripping.** `audio info|rip|verify`: read offset correction,
  burst, test & copy and paranoid modes, AccurateRip v1/v2 (online lookup
  opt-in), CD-TEXT, MCN, ISRC, pregaps, hidden track one audio, built-in FLAC
  encoder, WAV/FLAC per track or as an image with a cue sheet, and a rip log.
- **Burning.** `burn`: images (data, audio and mixed mode, CD-TEXT) or folders
  to CD-R/RW, DVD±R (DL), DVD±RW, DVD-RAM and BD-R/RE, with blanking,
  formatting, simulation, multisession and read-back verification. Off by
  default: needs `--write` and a confirmation naming the drive and medium.
  Tested against a writable virtual recorder only.
- **USB stick writer.** `write-image` writes and verifies a hybrid ISO or raw
  image to a removable disk, behind a dry run, safety gates and a confirmation
  of the disk's identity.
- **Virtual drives.** `vdrive mount|unmount|list|eject|load|daemon` makes an
  image or a `.dsr` project a system-wide optical drive through the vhba kernel
  module, optionally replaying captured damage; a per-user daemon brings drives
  back at the next start. `vdrive data-mount` exposes a data track read-only
  through FUSE and udisks2 without vhba. `vdrive probe` runs in process.
- **Diagnostics.** `diagnose` explains in plain language what is likely wrong
  with a disk or optical drive and the next safe step; `firmware
  identify|hash-package|match`; optical firmware status; a community database
  of controllers, failure modes, firmware hashes and optical drives (`db
  list|show|validate`), compiled in and citing public sources.
- **NAND reconstruction.** `nand reconstruct` rebuilds a linear image from a raw
  NAND dump and its metadata (BCH ECC, descrambling, spare-area FTL);
  `nand synth` makes a synthetic test dump.
- **Live progress.** `--progress jsonl` with a sector-map feed for `image`,
  `optical read` and `optical recover`; `--json` output for most commands.
- **Desktop app** (`drivesalvage-ui`, GTK4/libadwaita): Disc backup with a live
  sector map, retries in the same project and re-export; Disk rescue with the
  safety checks shown before anything is read, and resume; Images (inspect,
  extract, save damaged files, convert, verify); Create image; Drives (identity,
  SMART health); Work log for every job; Settings; keyboard shortcuts and an
  adaptive layout.
- **Safety model.** Read-only by default with compile-time allow-lists of every
  command that can be sent, each citing its standard; separate opt-in policies
  for drive state, burning and device writing; no decryption or protection
  removal; outputs never replaced without `--force`; the source is never the
  target.

### Packaging

- Debian package `drivesalvage` for Ubuntu 26.04 and Debian 13 (amd64), built
  by `scripts/release.sh`.
- Manual pages `drivesalvage(1)` and `drivesalvage-ui(1)`; bash, zsh and fish
  completions.
- udev rules for optical drives, FireWire AV/C devices and `/dev/vhba_ctl`
  (desktop-user access; no access to hard disks).
- Desktop entry and AppStream metadata for the app (`org.drivesalvage.Backup`);
  systemd user unit `drivesalvage-vdrive.service` (not enabled by default).
- User handbook (`docs/HANDBOOK.md`), installed with the other guides in
  `/usr/share/doc/drivesalvage/`.
- `drivesalvage --version` and the app's About dialog show the version and the
  git commit of the build.
