<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Changelog

All notable changes to drivesalvage are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `acronis info/verify/export`, `disk` and `unpack`: Acronis True Image
  backups read without Acronis software. `.tibx` disk and partition images
  (True Image 2020 and later): every version (full, incremental inside the
  file, differential in `NAME-000N.tibx`), split files, Zstandard chunks,
  AES-128/192/256 opened with **the user's own password** (tried once);
  `disk parts/files/extract/info` read a chosen version's disk or partition
  (`--backup-version`, `--backup-disk`, `--backup-part`), `acronis export`
  writes it as a raw image plus mapfile, `acronis verify` checks every page
  CRC-32C and chunk SHA-1. `.tib` file backups (2015 and later, full and
  incremental, not encrypted) list and extract with `unpack`, every block
  MD5-checked. Damaged or missing chunks, blocks, files and header copies
  are reported, never filled with invented data; hostile inputs are fuzzed.
  Clean-room from prose notes and our own sample backups, verified file by
  file against known data at every version
  ([docs/ACRONIS.md](docs/ACRONIS.md)). New crate `drivesalvage-acronis`;
  `appcore::acronis` for the app.
- `unlock` and `disk --unlock`: LUKS1/LUKS2, BitLocker (Windows 7 and later,
  To Go) and VeraCrypt/TrueCrypt volumes in a rescued image open read-only
  with **the user's own key**: passphrase, key file, BitLocker recovery
  password, user password, `.BEK` startup key or recovery key text file,
  VeraCrypt PIM, hidden volumes, cascades. `unlock info` shows the format,
  key slots or protectors and the state of every header copy without a
  key; `unlock test` tries the key once; `disk files/extract` read the
  decrypted view; `unlock export` writes a decrypted image with a mapfile.
  Damaged header copies fall back to the others; unreadable ciphertext stays
  unreadable (files touching it are damaged, never intact). Keys never on
  the command line, never logged, zeroed after use; no guessing, brute
  force or key recovery ([docs/ENCRYPTED.md](docs/ENCRYPTED.md)). New crate
  `drivesalvage-unlock` (pure Rust, RustCrypto); `appcore::encrypted` for
  the app.
- Desktop app: Burn shows what a write destroys as a red row with the
  device and size in bold, a live ✓/✗ under the identity field, and a
  write button that names the device and size (enabled only on a match).
  When writing is off, a "Writing is turned off" banner opens that
  setting. Nothing about what is allowed changed.
- Desktop app: a drive that stops answering is a persistent banner in the
  job's status panel with **Stop waiting** (a strip with "Show the job" on
  other pages), no longer a toast.
- Desktop app: `tests/layout.rs` `panels_fit_and_headers_hold_still`
  fails if any panel runs past the window or a page's header changes
  height between its states, at 1280x800 and 420x800 in every font.

- `unpack`: Microsoft Tape Format (NTBackup, Backup Exec) tapes and `.bkf`
  files: every backup set and medium listed, files and alternate data
  streams extracted with their times, damaged byte ranges per file, resync
  at the next valid block after damage, spanning over several media
  (`--next`). Encrypted, password-protected and LZS-compressed sets are
  listed, never decrypted. `tape read` points to `unpack` for MTF tapes.
- Desktop app: **Data tapes & archives** page. *Read a tape*: the SCSI tape
  drives with their cartridge, density and TapeAlert flags, `tape read` as a
  logged job with live counts (stop asks first) and each tape file's format
  with **Open**; rewind, load and unload only with **Allow tape motion**
  (off by default). *Archives*: open an archive, a `.bkf`, a tape read
  folder or a tape file with its bad blocks; MTF backup sets (encrypted
  ones explained, never decrypted), **Add next tape/file…** for spanned
  backups, the member tree with intact / damaged / lost / encrypted and the
  damaged byte ranges, extract the chosen members or all into a new folder
  (`appcore::datatape`, `appcore::archives`). Nothing is written to a tape.

- Desktop app: while a drive does not answer, the stall toast has a **Stop
  waiting** button, as the GTK app's banner had: the run stops waiting for
  the stalled command, saves what it has and ends (`appcore::stall`). The
  toast stays while the stall lasts.
- Desktop app: `--screenshot DIR --size WxH` renders the states at other
  window sizes.

### Removed

- **The GTK app `drivesalvage-ui`** (`crates/ui`), deprecated in 1.0.0-rc3:
  the Slint app `drivesalvage-gui` is the only desktop app. Building from
  source no longer needs the GTK 4 or libadwaita development files. Its
  settings, job index, work logs, alerts, library and timers were already
  shared with `drivesalvage-gui` and keep working unchanged. Upgrading from
  rc1 or rc2: if the **Drivesalvage** menu entry does nothing, log out and
  back in once. `scripts/ui-screenshots-gtk.sh` and
  `scripts/vtest/ui-burntest.sh` (which drove the GTK app's test hooks) are
  gone with it.

### Changed

- **Releases are built by GitHub Actions**, no longer on a maintainer's
  machine (`.github/workflows/release.yml`). A pushed `v*` tag runs the CI
  gate, checks the tag against the Cargo version and the CHANGELOG, builds
  the package with `scripts/release-in-container.sh` in the pinned Debian 13
  image, install-tests it on Debian 13 and Ubuntu 26.04, records a signed
  build provenance attestation for the `.deb` and `SHA256SUMS`, and creates
  a draft (pre-)release with the CHANGELOG section as notes for the
  maintainer to publish. Run by hand it is a dry run that makes no release.
  Check a download with `sha256sum -c SHA256SUMS` and
  `gh attestation verify` (README, Installing). New
  `scripts/release-notes.sh`; `scripts/release-in-container.sh` and
  `scripts/release-container-test.sh` also run with docker
  (`CONTAINER_ENGINE`). The CI workflow's actions are pinned to commit SHAs.
- Desktop app: one status vocabulary on every page, decided in Rust
  (`src/status.rs`): NEEDS INPUT, BLOCKED, READY (only when the primary
  action is enabled), WORKING, STOPPING, COMPLETE, DAMAGED, STOPPED,
  FAILED, PREVIEW (dry runs). Result lines take the outcome's colour; the
  Work log, Images and Disk rescue agree on damaged jobs (job end records
  now carry `"damaged": true`).
- Desktop app: the accent is blue (dark #5aa2f8, light #1f5fc0) instead
  of amber, so it no longer looks like the warning colour; a selected
  option is a tint fill, distinct from the focus ring.
- Desktop app: red is only for buttons that destroy data. Stop, Cancel,
  "Delete job…", "Delete preset…" and similar are neutral outlined
  buttons, and their questions use an outlined confirm button.
- Desktop app: toasts are only for confirmations and sit over the sidebar
  foot or in the narrow top bar, never over a control; a backup's result
  stays in its Result panel only.
- Desktop app: sector map legends wrap; page subtitles always take two
  lines so headers do not jump between states.

- `scripts/check.sh` (the CI gate) ends its test step with a count of the
  tests that passed without checking everything because an oracle tool, a
  fixture or a live virtual drive was missing, and lists them
  (`scripts/test-skips.sh`); docs/TESTING.md says which tests need what.
  The live vhba and helper tests now say when they skip. The blob guard
  also rejects Python byte code.
- README: screenshots of the desktop app (rendered with demo data), and the
  licence section says that the source is GPL-3.0-or-later and the
  `drivesalvage-gui` binary GPL-3.0-only (it links Slint).
- docs/HANDBOOK.md section 7 mentions `image --command-timeout`.
- docs/HWTEST.md: a new section on the disk side tested end to end on a SATA
  SSD behind a JMicron JM20337 USB bridge (identity, rescue with a USB
  disconnect, safety checks, lost partitions, file systems with damaged
  metadata, ZFS, Android, RAID, LVM, file backup, carving, the app's pages);
  ROADMAP "Needs hardware" updated; db/bridges.yaml notes the bridge's TRIM
  and INQUIRY behaviour.
- Docs describe the Slint app: the handbook's walkthroughs follow its pages,
  panels and buttons (and now cover Virtual drives, Error correction, File
  backup, Diagnose and the colour scheme); docs/UI.md (the GTK app's guide)
  is removed, its developer notes moved to docs/GUI.md; README and
  HANDBOOK have a note on upgrading from rc1 or rc2.

### Fixed

- Desktop app: the stall message said "Ctrl-C (Stop)"; the app's stop key
  is Ctrl+. and the message now names the job's Stop and Stop waiting.
- Desktop app: the Disc backup sector map could stay empty after a job
  when its size had not changed since start (it now asks for its size
  once the app is ready).

- Docs no longer say that nothing has been burned on a real drive:
  docs/BURN.md, docs/SAFETY.md and the handbook now describe the two-session
  CD-R burned and verified on 2026-12-22 (docs/HWTEST.md) and what is still
  untried (DVD, BD, rewritable media).
- docs/ROADMAP.md listed per-command timeouts for disk rescue as planned;
  they ship as `image --command-timeout` (READ (16) through SG_IO).
- docs/SAFETY.md: a stale version tag in a heading; the bug report form's
  version placeholder no longer names a release.
- Two Python byte-code files were committed by mistake; removed and
  ignored.
- `ecc repair --project` / `dsr repair` (and the app's **Repair with ECC…**)
  on a CD read raw (`optical read --mode raw`) found no ECC data: it searched
  the whole disc's 2352-byte sectors for ECC data made from a 2048-byte ISO.
  Each Mode 1 or Mode 2 Form 1 data track is now searched as a 2048-byte
  view of its user data (mixed-mode and multi-session discs included), for
  augmented ECC, dvdisaster RS02 or a sidecar `--ecc` file; the rebuilt
  blocks become full raw sectors (header, EDC, ECC P/Q), checked with the
  `cd-edc-ecc` check, and are added as the `ecc-repair` pass. `--track N`
  names the data track. When no ECC data is found, the message says which
  tracks and sector size were searched and suggests `--scan` when the header
  may be in an unreadable area.
- Desktop app without Inter (the fallback fonts DejaVu Sans, Noto Sans or
  Cantarell): headers fit the narrowest window, buttons stay inside their
  panels and the Disc library's record shows its buttons at 1366x700. In
  the narrow layout, Create image, Audio CD, Virtual drives, File backup
  and Files keep only the main button in the title row; the others go on
  a row of their own. The library's record shows its buttons (or the notes
  being edited) right under the disc's state, before its details. A
  button's key hint ("Ctrl+↵") gives way when its button has no room
  for it (Disc backup's "Start backup" beside "Open project…"); field
  labels wrap ("Save as preset" ran past the library's Batch panel);
  About's "Open folder" and File backup's "Clear folders" have rows of
  their own. The layout tests run with Inter and with every installed
  fallback font, set explicitly, so they no longer depend on the build
  machine's fonts, and check every panel's buttons; CI installs both.
  `DRIVESALVAGE_GUI_FONT_SANS` / `_MONO` choose the fonts by name.
- `image`: an image, mapfile or case log in a folder on ZFS or btrfs is no
  longer refused as "cannot tell which disk holds it": the pre-check finds
  the disks through the pool's devices (`zpool list`) or
  `/sys/fs/btrfs`, and refuses only when one of them is the source drive.
  Found imaging a USB SSD to a ZFS dataset (docs/HWTEST.md).
- `image --dry-run` with `--wait-reconnect` on a partition now refuses as
  the real run does (a partition cannot be recognised when its disk comes
  back), in place of reporting OK.
- `identify` and `diagnose` of a disk behind a USB bridge name the bridge
  from `db/bridges.yaml` with its notes (as they did for optical drives
  only), and `identify` says when the kernel sends no TRIM through it.
  `identify` without root says that it needs root.
- FAT: when the first FAT was overwritten with zeros (rescued, but wrong),
  chains ran into "free" clusters and most files were marked damaged. A link
  that is free in the active FAT but part of a chain in the other copy is now
  taken from that copy, counted and reported; on a real FAT32 partition with
  its first 64 KiB of FAT zeroed, all 45 files came back intact (42 were
  damaged before).
- HFS+: a volume whose header at byte 1024 was wiped was not found at all
  ("no file system"), on a whole disk or as a partition; it is now found
  through the alternate header 1024 bytes before its end, and read from it.
- `disk` on a `.dsvol` (RAID or LVM volume file) whose members are disks:
  without root the error now says that reading the disks needs root.
- `image --wait-reconnect`: while the source was away, a disk of the same
  size on the other transport (a 256 GB NVMe system disk while a 256 GB USB
  SSD was unplugged) was sent the source's ATA identify ioctl (the NVMe
  driver refused it). Disks on the other transport are now ignored by name,
  without any command.
- `disc salvage` (and the app's Salvage) ran PhotoRec with every file type
  enabled, including types PhotoRec leaves off because they match too easily:
  over a wiped SSD partition one of them carved each 80 KiB of zero-filled
  space as a "dovecot" file (12,810 files) and 21 of 24 photos were lost
  inside them. PhotoRec now uses its default file types: all 24 JPEGs and 8
  PNGs came back byte for byte.
- `backup verify` named a damaged file only in the oldest snapshot that
  holds it: a folder that did not change between runs (the same tree) was
  checked once, so later snapshots, the latest included, looked intact
  although restoring them hits the damage. Every snapshot is listed now.
- `backup restore`, `verify`, `list` and `ls` work on a repository mounted
  read-only (they failed creating the lock file).
- `disk`: a volume reformatted as XFS or btrfs over an old ext4 one (no
  TRIM, so the old ext4 backup superblock at 128 MiB survived) was read as
  the old ext4. A file system whose primary structure is valid now wins over
  one found only through a backup copy.
- `disk parts --search` (and the app's search for lost partitions) finds
  XFS, btrfs, HFS+/HFSX, F2FS, EROFS and APFS volumes too, with their sizes;
  it found only FAT, exFAT, NTFS and ext, so after a wiped GPT the XFS and
  btrfs partitions of a real disk were missing.
- Desktop app: a SATA disk behind a USB bridge is listed under its ATA model
  (from udev's `ata_id`) in place of the bridge's split INQUIRY strings; the
  Drives page shows its firmware revision and calls an SSD an SSD (usb-storage
  marks every USB disk rotational).
- Desktop app: the Disc library's catalogue no longer runs past its panel
  at 1280x800: the selected disc's record scrolls in its own column, "Read
  again" has a row of its own, and in the narrow layout the panel grows
  with its tab.
- Desktop app, narrow layout: the Disc library's "Start batch" no longer
  runs past the window's right edge; "Run in service" and "Retry discs…"
  go on a row of their own under the title. Every page's header is checked
  at the narrowest window (420 px).
- Desktop app, narrow layout: Settings scrolls again (its column had no
  height to scroll, so the settings below the fold were out of reach by
  mouse and keyboard), and Tab scrolls the focused setting into view.
- `drivesalvage quality --graph`: the x axis is labelled at round steps (1,
  2 or 5 x 10^n sectors, shown as 50k or 1.5M) from 0, with the exact last
  LBA at the right edge, in place of raw zone edges such as 189807; labels
  never overlap, from a few sectors to a BD-XL.
- Release: the package file is named as GitHub serves it (`.rc` in place of
  `~rc`), so `sha256sum -c SHA256SUMS` works on downloaded files, and the
  install commands in README and HANDBOOK name the file people download.
- Desktop app: Settings › Opt-in said the drive-state helper was "not in
  this version"; it shipped in rc3. The panel now shows whether the helper
  and pkexec are installed, and how the helper is used.
- The package's copyright file said `drivesalvage-gui` was not part of the
  package; it now says the app is included and that it is GPL-3.0-only as a
  whole (Slint).

## [1.0.0-rc3] - 2026-12-23

### Added

- **New desktop app** `drivesalvage-gui` (Slint, docs/GUI.md): every page of
  the GTK app (Disc backup, Audio CD, Disc library, Disk rescue, Files,
  Diagnose, Images, Salvage, Create image, Burn, Error correction, Virtual
  drives, Drives, Work log, Tape capture, Settings) plus **File backup** and
  **About** (version, licences of every crate, a diagnostics bundle). A dark
  "console" design with a light palette (Settings: system, light or dark),
  checked for WCAG 2.2 AA contrast; keyboard operation throughout (the GTK
  app's shortcuts, Ctrl+Return / Ctrl+. for the page's job, F10 menu,
  shortcuts sheet), a layout down to 420 px wide, accessible roles and live
  regions. Closing while a job runs asks first; a desktop notification when
  a job ends. File and folder choosers through the XDG desktop portal.
  `--demo` (made-up drives, no device I/O) and `--screenshot DIR`
  (headless, software renderer). The app logic shared by both apps is the
  new toolkit-free crate `drivesalvage-appcore`.
- **Drive-state helper** (docs/HELPER.md): `optical read --allow-drive-state`
  and the app's *Drive speed and retries* setting no longer need root. A
  separate program, `/usr/libexec/drivesalvage/drivesalvage-helper`, started
  through pkexec (polkit action `org.drivesalvage.drive-state`, admin
  password once per read), sends only SET CD SPEED, SET STREAMING and the
  Read Retry Count MODE SELECT, to the one drive named, inside a Landlock and
  seccomp sandbox, and puts the drive's settings back when the read ends or
  the client dies.
- **Stall detection** (docs/STALLS.md): every SG_IO command runs on an I/O
  thread of its own and is watched; a drive or USB bridge that stops
  answering is reported every 10 s (text, `stall` lines in `--progress
  jsonl`, a warning in the app) instead of freezing the read. Ctrl-C (or
  Stop in the app) stops waiting for a command past its own timeout, saves
  what was read and ends with exit status 3.
- **ZFS pool recovery** (`zfs info | labels | uberblocks | datasets | ls |
  extract | scan`, docs/ZFS.md): reads pools from member images without the
  ZFS module and without `zpool import`: damaged labels, missing members,
  rewind to an older transaction group, RAID-Z and mirror rebuild,
  destroyed pools and datasets, snapshots, zvols; LZ4, gzip, ZLE, LZJB and
  zstd. Encrypted datasets are reported, never decrypted. New crate
  `drivesalvage-zfs`.
- **md RAID, LVM2 and hardware RAID** (`raid examine | assemble | lvm |
  guess`, docs/RAID.md): md 0.90/1.x linear, RAID 0/1/4/5/6/10 with the
  md parity rotations, missing or damaged members rebuilt from parity or
  copies; LVM2 linear, striped and mirror volumes; level, rotation, chunk
  size and member order guessed for disks without metadata (hardware RAID);
  volumes saved as `.dsvol` and read by `disk files`. New crate
  `drivesalvage-raid`.
- **Disk image containers**: qcow2 (v2/v3, compressed, backing files), VMDK,
  VDI and EWF/E01 readers, next to VHD/VHDX (docs/FORMATS.md).
- **More file systems** in `disk files` and the Files page: btrfs, XFS,
  HFS/HFS+ and APFS (read-only, damage-aware; encrypted APFS volumes are
  reported, not opened), see docs/DISKFS.md.
- **Android** (`android info | files | extract | unsparse | ...`,
  docs/ANDROID.md): GPT dumps, sparse and `super` images with A/B slots,
  boot and vbmeta images, EROFS and F2FS, `adb backup` files. FDE, FBE and
  encrypted backups are recognised and reported, never decrypted. New crate
  `drivesalvage-android`.
- **SCSI disks and tapes** (docs/SCSI.md): `identify` and `logs` with
  `--type scsi` (INQUIRY, VPD, LOG SENSE, grown defects, the ATA identity
  behind a SAT layer), sense-aware imaging and reconnection by VPD
  identity; `tape` identifies SCSI tape drives and reads every tape file
  with its bad blocks listed. All commands read-only and allow-listed.
- **File backup** (`backup init | run | list | restore | verify | prune |
  schedule ...`, docs/FBACKUP.md, the app's **File backup** page):
  versioned, content-defined deduplicating backups of folders into a
  repository on another disk or a NAS, with optional Reed-Solomon parity,
  full and quick checks with repair, retention rules with a dry run,
  restore of a snapshot, a folder or one file, hard links kept, and
  schedules as systemd user timers (off until switched on). New crate
  `drivesalvage-fbackup`.
- **Damaged archives** (`unpack info | list | extract`, docs/UNPACK.md): tar,
  cpio and zip, also inside gzip, bzip2, xz or zstd, and LTFS tapes, read
  around holes (with a ddrescue mapfile): every member intact, damaged or
  lost; a zip without its central directory. New crate `drivesalvage-unpack`.
- **Media file repair** (`salvage FILE`, docs/SALVAGE.md): MP4/MOV (every
  sample checked, keyframes, a playable copy with a rebuilt `moov`, also
  fragmented files), WAV/AIFF, MPEG-TS and AVI.
- **Floppy disks from flux** (`floppy info | decode | map`,
  docs/FLOPPY.md): SuperCard Pro, KryoFlux and HFE flux images and G64;
  IBM PC MFM and FM, Amiga, Apple II (DOS 3.3, ProDOS and DOS 3.2),
  Commodore 1541 and Macintosh 400K/800K GCR, with voting over revolutions;
  ImageDisk and Teledisk import; sector image plus ddrescue mapfile, `.d64`
  with error bytes or DiskCopy 4.2. New crate `drivesalvage-flux`.
- `optical read --sweep-drive-retries N`: the drive's own retries for the
  first sweep and the gap fill only.
- Desktop and archive batches wait for the system's udev/blkid probe of a
  newly inserted disc before reading it.

### Changed

- **The package installs the new desktop app** `drivesalvage-gui` (desktop
  entry *Drivesalvage*, `man drivesalvage-gui`) instead of the GTK app. The
  package no longer depends on GTK 4 or libadwaita; it depends on the
  Wayland/X11 client libraries, xkbcommon, fontconfig and OpenGL the new
  app loads, and recommends `xdg-desktop-portal`.
- **The GTK app `drivesalvage-ui` is deprecated**: no longer packaged, kept
  in the source tree (built and tested) for one more release candidate as
  a fallback, and removed after 1.0.0-rc3. Its `--help` and About say so.
  Both apps share settings, the job index and work logs.
- The Slint app needs Rust 1.96; the rest of the workspace keeps 1.93. CI
  checks both.
- Release packages are built in a pinned Debian 13 container
  (`scripts/release-in-container.sh`), so the package needs only glibc 2.41
  and installs on Debian 13 as well as Ubuntu 26.04.
- Optical reads: an adaptive first sweep and a steadier gap fill; quality
  scans skip the rest of a bad area with a time limit per area.
- Audio rips on drives the database marks as C2-unreliable mark tracks
  "unverified" unless AccurateRip matched; `--verify-reads N` re-reads and
  votes; ISRC and MCN are used only when well-formed, and a placeholder a
  drive repeats for every track is rejected.
- Drive database: USB enclosures and bridges, matched by USB id or the
  enclosure's INQUIRY (docs/DB.md).
- The quality graph draws unscanned sectors as a hatched band with a legend
  entry.

### Fixed

- Optical reads: a short transfer (GOOD status with fewer bytes) fails the
  command's sectors instead of stopping the run; a one-sector C2 read a USB
  bridge cuts short is sent again with the block error layout.
- A drive that does not read into the lead-out no longer makes the last real
  audio sector unreadable: the missing overread samples are silence and
  reported.
- `burn` keeps INDEX 02 and higher in the SAO cue sheet.
- Quality scans counted the first sector of a zone in the zone before when
  the zone count does not divide the disc (seen on a real DVD+R): the graph
  of a clean scan showed a "not scanned" sliver.
- A report that cannot be written (a full disk) is exit status 74, not a
  panic.
- Job folders of the same kind started in the same millisecond (batches on
  several drives) no longer collide.
- The app probes only the drive it was asked about.
- Audio CD: the verdict of "Verify a rip…" no longer disappears when the
  drive list refreshes.
- File backup tests no longer flake when a sibling test spawns a process
  while a repository lock is held.

### Security

- ZFS: `ruzstd` 0.9.1 (RUSTSEC-2026-0344, a crafted zstd block could expand
  to gigabytes); ZFS blocks come from untrusted disks.
- Root is no longer needed for drive speed and retry settings: the
  privileged part is the small, sandboxed helper above, limited by polkit to
  local active sessions, to one drive and to three allow-listed commands.
- The new readers (ZFS, RAID and LVM, disk containers, file systems,
  Android, archives, media, flux) are tested with truncated, bit-flipped and
  hostile inputs.

## [1.0.0-rc2] - 2026-12-22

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
- **Archive batches use them**: `archive run|retry --alert` sends the
  batch's alerts (per disc, drives idle, storage low between discs, loader
  problems, batch completed; failures go to the batch log), `--names`
  names audio CDs from MusicBrainz after archiving ("needs a name" when
  several releases match), and `--loader SPEC` lets a robot feed each drive
  (damaged, refused and unfinished discs go to the reject bin). New
  `names` and `loader` lines in `--progress jsonl`. The app's batches send
  alerts too and have a *Name audio CDs from MusicBrainz* switch (off).
- **Background service** (opt-in, off by default; `service enable |
  disable | status | config | call | watch | library-check`,
  docs/SERVICE.md): archives discs as they are inserted, also while the
  app is closed, with a job queue that survives restarts. A systemd user
  unit is installed but never enabled by the package. Local control API on
  an owner-only Unix socket (docs/API.md): status, start/stop a batch, stop
  one drive, eject, pause/resume intake, batch reports, catalogue search,
  limits for the next disc, and an event stream; versioned, idempotent
  requests. The Disc library page gets a **Background** group (keep
  archiving in the background, take in new discs, MusicBrainz names, weekly
  library check) and becomes the service's client while it runs: its batch
  live, **Stop This Drive** per drive card.
- `scripts/vtest/servicetest.sh`: the service on two virtual drives.
- **Write offset for audio burns** (`burn --write-offset N|auto`): audio is
  sent shifted by the drive's write offset (from the new `write_offset`
  field of the drive database with `auto`), and audio verify compares
  offset-corrected, reporting the shift it found (`--read-offset N|auto`).
  docs/BURN.md explains why a same-drive raw verify cannot see a write offset.
- **`burn --simulate --reload`**: reloads the tray after a simulation and
  reports the real disc state; drives show the simulated state until then.
- **Desktop services holding a drive**: `optical read`, `archive run|retry`
  and `burn --write` report udisks mounts and gvfs-cdda holders;
  `--release-desktop` (opt-in) asks udisks and gvfs to let go and never kills
  programs (docs/SAFETY.md).
- **Agreeing audio reads** (`--agree N` for `optical read|recover|merge` and
  `dsr merge`, default 2): an audio sector counts as recovered once N reads
  without C2 errors are identical, and is no longer re-read every pass
  (docs/RECOVERY.md).
- **Disc codes in dsr exports**: `optical read --project` keeps the catalog
  number, ISRCs and CD-TEXT packs; `dsr export` writes them to the cue sheet
  (CATALOG, ISRC, TITLE/PERFORMER/SONGWRITER) and the CloneCD file (CATALOG,
  ISRC, `[CDText]`).
- **`audio compare SOURCE RIP`**: sample-exact comparison of a rip with its
  source (WAV, FLAC, raw PCM, a folder of tracks or a disc image) after
  finding the shift between them; reports differences, dropouts and the
  edge samples only one side has.
- **Hardware test kits** (`scripts/hwtest/`, docs/HWTEST.md): guarded
  scripts for a real drive (found by its serial; dry run, simulation and a
  typed or given confirmation before any write; a new result folder with a
  manifest of every file's SHA-256): an Enhanced CD (audio with CD-TEXT,
  then a data session with RS02 ECC), DVD±R data with ECC, a stepwise
  scratch protocol with a trend table, a second-drive re-read and an opt-in
  BD speed/retry test. `mock.sh` runs them all on DSTEST virtual drives.
- **`desktop::claim`**: the desktop-hold check as a library function; the
  background service logs a udisks mount or gvfs-cdda holder of a drive
  before it starts a job (it never releases one unattended).
- **Virtual drive failure delay** (test-only): failing conditional sectors
  take a configurable time per try, scaled by the Read Retry Count.
- **Disc quality scans** (`drivesalvage quality <DEVICE> [--graph OUT.svg]`,
  docs/QUALITY.md): C2 errors per zone on CDs (READ CD C2 pointers), a
  read-speed and retry scan on DVD, BD and CDs without C2 reporting, with
  slow-zone detection, a plain verdict, JSON and an SVG graph. C1, PI/PO and
  LDC/BIS need vendor commands and are not shown.
- `optical identify` on recordable CDs shows the ATIP: lead-in and lead-out,
  the disc maker (public lead-in table) and the dye strategy, and the last
  possible lead-out.

### Changed

- **`optical read` and `optical recover` skip bad areas first** (on by
  default, docs/RECOVERY.md): the first pass jumps over failed chunks with a
  growing skip instead of reading them sector by sector (about 20 s per bad
  sector on a real drive), so the whole disc is read once before any bad
  area; later passes fill the gaps inwards from both edges, before failed
  sectors are retried. `--skip-max N`, `--gap-time S` (time cap per gap per
  pass), `--no-skip` (the old behaviour). Slow failed reads are counted and
  the summary suggests `--allow-drive-state --drive-retries N`.

- Minimum supported Rust version is 1.93 (what the locked dependencies
  need); CI checks it.
- 7z archives in firmware packages are read with `sevenz-rust2` instead of
  the unmaintained `sevenz-rust`; the desktop app's timestamps use `jiff`
  instead of the unmaintained `chrono`. Job folder names and work-log
  timestamps are unchanged.
- The Mac OS Roman table for HFS names now comes from the WHATWG Encoding
  Standard (BSD-3-Clause); the mapping is the same.

### Fixed

- `optical identify` on a blank disc no longer reports READ TOC and READ
  CAPACITY as failed steps; they are listed as skipped.
- A session's last track ends at that session's lead-out in `optical
  identify` (it ran on to the next session).
- Burn results say "1 session, next session open" for an appendable disc
  (JSON `sessions_closed`, `open_session`), and never report the simulated
  state of a `--simulate` run as the disc's state.
- Profile 0008h shows as "CD-ROM" (and every MMC-6 profile has a name).
- An all-zero ISRC shows as "-" in `audio info` and the rip log.
- `disc files` on a multi-session image whose first session is audio no
  longer reports unreadable volume recognition sectors there.
- `dsr export -o DIR/x.cue` creates `DIR` when it does not exist.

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
