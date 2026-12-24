# Roadmap

Where drivesalvage stands and where it is going. The milestone labels (M1,
M2, ...) are used in the code and the other documents to refer to parts of
this plan. Nothing here is a promise of a date.

These stay the same whatever is added:

- **Native application.** Rust with native OS interfaces (SG_IO, ioctls, the
  kernel's block, SCSI and FireWire interfaces) and a native desktop app
  (Slint, drawn by the app itself). No Electron,
  webview or browser-based UI. Core work (imaging, error
  correction, image formats, mastering, burning) is implemented in Rust;
  external tools such as GNU ddrescue, xorriso or PhotoRec are optional
  backends or cross-checks, never a hard dependency of a core feature.
- **Read-only by default.** Every command sent to a device is on a
  compile-time allow-list with an effect class and a citation; anything that
  changes a medium or a device is off by default ([SAFETY.md](SAFETY.md)).
- **Clean room.** Code is written from public standards, public format
  documentation and our own observations ([CLEANROOM.md](CLEANROOM.md),
  [PROVENANCE.md](PROVENANCE.md)).
- **Recovery only.** No decryption and no protection defeat (see
  [Out of scope](#out-of-scope)).

## Done (after 1.0.0-rc3)

| What | Guide |
|---|---|
| The GTK app `drivesalvage-ui` (`crates/ui`), deprecated in rc3, is removed; the Slint app is the only desktop app and the handbook describes it | [HANDBOOK](HANDBOOK.md), [GUI](GUI.md) |
| Tested on real hardware, a SATA SSD behind a USB-SATA bridge: identity and SMART through SAT, disk rescue with resume and a real USB disconnect and reconnect, the safety checks, lost partitions, every disk file system with damaged metadata, ZFS, Android images, md RAID 1, LVM, file backup and carving, and the app's Drives, Disk rescue and Files pages | [HWTEST](HWTEST.md#usb-sata-bridge-and-ssd-december-2026) |

## Done (1.0.0-rc3)

| What | Guide |
|---|---|
| The desktop app `drivesalvage-gui` (Slint): every page of the GTK app plus File backup and About; it is the app the package installs. The GTK app `drivesalvage-ui` is deprecated and no longer packaged | [GUI](GUI.md) |
| Drive-state helper: drive speed and retry settings without root, through polkit, sandboxed, restored when the client dies | [HELPER](HELPER.md) |
| A drive that stops answering is reported and the read can be stopped | [STALLS](STALLS.md) |
| ZFS pool recovery (damaged labels, rewind, RAID-Z, destroyed pools and datasets, zvols) | [ZFS](ZFS.md) |
| md RAID, LVM2 and RAID layout guessing; qcow2, VMDK, VDI and E01 images | [RAID](RAID.md), [FORMATS](FORMATS.md) |
| btrfs, XFS, HFS/HFS+ and APFS readers; Android partitions and images | [DISKFS](DISKFS.md), [ANDROID](ANDROID.md) |
| SCSI disks (identify, logs, imaging) and SCSI tapes (read with bad blocks listed) | [SCSI](SCSI.md) |
| File backups: versioned, deduplicated, parity, checks, retention, timers, hard links | [FBACKUP](FBACKUP.md) |
| Damaged archives (tar, cpio, zip, compressed streams, LTFS) and media files (MP4/MOV, WAV/AIFF, MPEG-TS, AVI) | [UNPACK](UNPACK.md), [SALVAGE](SALVAGE.md) |
| Floppy flux images: IBM MFM/FM, Amiga, Apple II (incl. DOS 3.2), Commodore 1541, Macintosh GCR; SCP, KryoFlux, HFE, G64, IMD, TD0 | [FLOPPY](FLOPPY.md) |
| Fixes from real CD and DVD tests: short transfers and cut-short C2 reads behind USB bridges, lead-out overread, ISRC/MCN checks, C2-unreliable drives, quality zone counting | [HWTEST](HWTEST.md), [AUDIO](AUDIO.md), [QUALITY](QUALITY.md) |

## Done (1.0.0-rc2)

| What | Guide |
|---|---|
| Files from disks and memory cards: MBR/GPT and lost-partition search; FAT12/16/32, exFAT, NTFS and ext2/3/4 with deleted files | [DISKFS](DISKFS.md) |
| Batch disc archiving: catalogue, search, duplicates, export; several drives at once, limits, presets, batch reports, copy-protection check (detection only) | [ARCHIVE](ARCHIVE.md) |
| Opt-in background service with a local control API | [SERVICE](SERVICE.md), [API](API.md) |
| Alerts, library bit-rot check, opt-in MusicBrainz names, robot loader interface | [ALERTS](ALERTS.md), [ARCHIVE](ARCHIVE.md), [AUDIO](AUDIO.md), [LOADER](LOADER.md) |
| Disc quality scans; skip-past-damage-first reading; write offset; hardware test kits | [QUALITY](QUALITY.md), [RECOVERY](RECOVERY.md), [BURN](BURN.md), [HWTEST](HWTEST.md) |

## Done (1.0.0-rc1)

What each part does is in [CHANGELOG.md](../CHANGELOG.md) and the user
guides; parts that have only been tested against virtual devices are listed
under [Needs hardware](#needs-hardware).

| Milestone | What | Guide |
|---|---|---|
| M1 | `identify` and `logs`: ATA (through SAT) and NVMe identity, SMART and logs, standard commands only | [HANDBOOK](HANDBOOK.md) |
| M2 | Disk rescue: a native engine compatible with GNU ddrescue mapfiles, safety pre-checks, reconnect handling, read timeouts, case logs | [HANDBOOK](HANDBOOK.md) |
| M3 | Community database of controllers, failure modes, firmware hashes and optical drives; `diagnose` | [DIAGNOSE](DIAGNOSE.md), [DB](DB.md) |
| M5 | Offline NAND pipeline: BCH ECC, descrambling, reconstruction from raw dumps | `drivesalvage nand --help` |
| M7 | Optical recovery: multi-pass, multi-drive reads into `.dsr` projects, per-file damage reports, salvage of damaged photos and media, opt-in drive read speed and retry count | [RECOVERY](RECOVERY.md), [DISCFS](DISCFS.md), [SALVAGE](SALVAGE.md) |
| M8 (host side) | Drives with special firmware: OmniDrive's publicly documented READ DISC RAW command, used only on a drive identified as running it; opt-in retry strategies (FUA re-reads, reverse and varied retries) | [OMNIDRIVE](OMNIDRIVE.md) |
| M9 | Virtual optical drives through the vhba kernel module, with optional replay of captured damage; read-only data mounts | [VDRIVE](VDRIVE.md) |
| M10 | Mastering ISO 9660/Joliet/Rock Ridge/UDF and bootable images; burning CD/DVD/BD; writing images to USB sticks | [BURN](BURN.md), [WRITE-IMAGE](WRITE-IMAGE.md) |
| M11 | Image formats and conversion, the `.dsr` project format, redump-style hashes and DAT verification, Reed-Solomon error-correction data | [FORMATS](FORMATS.md), [VERIFY](VERIFY.md), [ECC](ECC.md) |
| M12.1 | Firmware identification with standard commands; matching against hashes of vendor update packages the user provides | [DIAGNOSE](DIAGNOSE.md) |
| | Secure audio CD ripping (offsets, AccurateRip, CD-TEXT, FLAC) | [AUDIO](AUDIO.md) |
| | DV and HDV tape capture from camcorders over FireWire | [DV-CAPTURE](DV-CAPTURE.md) |
| | Desktop app for disc backup, disk rescue, images, burning, tape capture and work logs (GTK 4; replaced by the Slint app in rc3) | [HANDBOOK](HANDBOOK.md) |

Drive types with special firmware (LibreDrive, OmniDrive) are detected
conservatively: only by a method that the firmware project's own public
documentation describes, using commands already on the allow-list. Where no
such method is documented, the status is reported as unknown and the drive is
used like any other ([DIAGNOSE](DIAGNOSE.md), `db/optical/`).

## In progress

- Testing and fixes for the 1.0.0 release.
- Validation on real hardware of the features listed under
  [Needs hardware](#needs-hardware).
- The open provenance questions listed in [PROVENANCE.md](PROVENANCE.md).

## Planned

- Disk rescue reads through SG_IO READ (10)/(16) with per-command timeouts, if
  the per-disk timeout proves too coarse.
- More recovery workflows in the desktop app, and an optional terminal
  interface for use over SSH.
- Virtual drives as a USB gadget (`f_mass_storage` with `cdrom=1`), so a small
  board can present an image to another computer as a USB CD drive.

## Needs hardware

These features exist and are tested against virtual devices (in-process
drives, vhba, scsi_debug, a simulated camcorder) but not yet on the real
hardware named. Reports from users who own it are welcome
([CONTRIBUTING.md](../CONTRIBUTING.md)).

- Burning on real recorders: the checklist in [BURN.md](BURN.md).
- Drive read speed and retry count on real drives: the checklist in
  [SAFETY.md](SAFETY.md).
- OmniDrive raw reads on a drive running OmniDrive firmware.
- DV and HDV capture from real camcorders over FireWire.
- SCSI tape reads on a real tape drive (tested on `scsi_debug` tapes), and
  native SCSI or SAS disks (tested on `scsi_debug`; a SATA SSD behind a
  USB-SATA bridge was tested through the SCSI path, [SCSI.md](SCSI.md)).
- A real drive or USB bridge that stops answering (the stall watchdog is
  tested with a simulated drive that never answers; a real USB disconnect
  and reconnect during imaging was tested, a hang was not;
  [STALLS.md](STALLS.md)).
- The drive-state helper on a real drive (tested on virtual drives;
  [HELPER.md](HELPER.md)).
- Floppy decoding of captures made from real disks with real flux hardware
  (tested with flux files made from generated images by a black-box
  converter; [FLOPPY.md](FLOPPY.md)).
- The desktop app `drivesalvage-gui` on a real optical drive (its pages are
  tested with the demo backend and, for Disc backup, Audio CD, Disk rescue,
  Error correction and File backup, on virtual drives and image files;
  [GUI.md](GUI.md)).

These plans need hardware before work can start:

- **M4, M6: controller plug-ins**, read-only: extended identity, ROM-mode
  detection and system-area reads for SSD controller families (first
  candidates Phison PS3111 and Silicon Motion SM2258/SM2259). Each needs a
  reviewed spec in `docs/specs/` written by a separate researcher
  ([CLEANROOM.md](CLEANROOM.md)), and every vendor command must be shown to be
  read-only on a sacrificial drive before it enters the allow-list.
- **M12: firmware and system-area backups**, read-only, safest first: dumps of
  SPI boot-ROM chips through a programmer (CH341A with a SOIC-8 clip, or
  FT2232H) with a native driver and several compared reads; hard-disk service
  areas over vendor commands, one family at a time with a spec; vendor log
  pages of NVMe drives. Commands that unlock a vendor mode count as a state
  change and get their own effect class and confirmation.

## Not planned for now

- Write features for disk and SSD controllers (uploading a ROM-mode loader,
  rebuilding a translator). They would each need their own policy, an
  interactive confirmation and a validation record on a sacrificial drive.
- Image formats that have no public specification: PowerISO DAA (beyond
  version 0x100), MagicISO UIF, BlindWrite B5T/B6T, Alcohol MDX and MDS
  version 2 ([PROVENANCE.md](PROVENANCE.md)).
- Transports for Windows and macOS before Linux is solid.

## Out of scope

- **Decryption** of CSS, AACS, BD+ or CPRM, keys or key handling, and loading
  libraries such as libdvdcss or libaacs. Encrypted discs are imaged
  bit-for-bit and stay encrypted; drivesalvage may only detect and report that
  a protection is present.
- **Defeating copy protection**: profiles for SafeDisc, SecuROM, StarForce
  or similar, console authentication spoofing, synthetic protection
  signatures, hiding virtual drives from blacklists. Preserving
  protection-significant data that a disc really contains (sub-channel,
  timing, intentionally bad sectors) and replaying captured damage in a
  virtual drive are recovery features; they are opt-in and never generate or
  alter such data.
- **Firmware flashing** of users' drives, custom drive firmware, firmware
  modification or signature bypass, and defeating SED/Opal or ATA security.
- **Shipping firmware.** The project never hosts or ships vendor firmware;
  the database holds hashes only.
- **Mechanical repair** of hard disks (heads, platters, PCB ROM transplants).
  `diagnose` says when a drive needs a lab.
