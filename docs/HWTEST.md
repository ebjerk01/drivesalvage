<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Hardware test kits

Scripted tests for a real drive and real discs, in `scripts/hwtest/`: burn
known content, read it back with everything drivesalvage has, damage the
disc in steps and measure what is still recovered. Every number is compared
with a known truth (generated audio and files), not with another program.
The same scripts run against DSTEST virtual drives (`mock.sh`), which is how
they are tested. Virtual drives and the vtest scripts: docs/VTEST.md.

| Kit | Writes | What it does |
|---|---|---|
| `enhanced-cd.sh` | one blank CD-R | session 1: generated audio with CD-TEXT, a catalog number, ISRCs, pregaps; session 2: known files with RS02 ECC; then the baseline |
| `dvd-data.sh` | one blank DVD±R | known files with RS02 ECC filling the disc; then the baseline |
| `scratch-step.sh` | nothing | after each round of damage: read, compare with the truth, ECC repair, rip, quality scan; `trend.json` |
| `reread.sh` | nothing | the same disc in a second drive, alone and completing the first drive's project |
| `bd-speed.sh` | nothing (drive settings, opt-in) | read speed and drive retries on a BD (any disc): defaults against slow reads with more retries |
| `mock.sh` | virtual discs only | all of the above on DSTEST drives it starts itself, with the guards |

## Guards

Every kit:

- refuses to run without `--device SERIAL`, the drive's serial number as
  `drivesalvage optical identify /dev/srN` shows it. The drive is found by
  that serial among the optical drives (or only at `--dev /dev/srN`), never
  by a guessed node; a serial that two drives share needs `--dev`.
- skips DSTEST virtual drives in a real run, and in `--mock` mode accepts
  only a DSTEST drive given with `--dev`;
- before writing: a dry run, the burn identity (`SERIAL:MEDIUM`) confirmed
  (typed at the prompt, or `--confirm SERIAL:MEDIUM`), a simulation on media
  that have one (CD-R/RW, DVD-R/RW: test write, then the tray is reloaded and a
  second dry run must show the same blank or appendable disc), then the burn
  with verify. DVD+R and BD-R have no simulation: the dry run is the
  rehearsal.
- writes its results to a new folder `OUT/KIT-UTCTIME-SERIAL` (`--out`,
  default `./hwtest-results`; never an existing folder) with `logs/` (each
  step's output), `steps.jsonl` (command, exit status, time) and
  `manifest.json` (kit, device identity, options, steps, failed steps, and
  every file with its size and SHA-256).

The binary is `$DRIVESALVAGE` or `drivesalvage` on `PATH`. A kit exits 0 when
no step failed. In `scratch-step.sh` and `reread.sh` the comparisons are
results, not failures (a damaged disc is expected to differ); their exit
status only says whether every tool ran.

## Enhanced CD

```sh
scripts/hwtest/enhanced-cd.sh --device SERIAL [--speed 16x] [--write-offset auto] \
    [--minutes 30] [--files-mb 100] [--passes 3]
```

One CD-R, two sessions, which covers burning (SAO audio with CD-TEXT, TAO
data appended at the next writable address), audio ripping, raw reads of
both sessions, BIN/CUE and CloneCD exports and the ECC:

1. The truth in `truth/`: `audio/` (WAV tracks of tones and noise, never
   silent, the same for the same `--minutes`/`--tracks`; `session1.cue` with
   CATALOG, TITLE/PERFORMER, ISRCs on odd tracks, 2-second pregaps stored in
   the files, an INDEX 02 on track 3) and `files/` (PNG pictures, text,
   binary files, `SHA256SUMS`).
2. Session 1 burned with `--multisession` (left open).
3. Session 2: the files mastered as ISO 9660 for the session's start address
   (`xorriso -as mkisofs -C 0,NWA`, which must be installed), augmented with
   RS02 ECC to fill the rest of the disc (`ecc augment`, kept as
   `session2-ecc.iso`, the truth of the data track), burned TAO at the next
   writable address; this closes the disc.
4. The baseline, all read-only: `audio info`; a multi-pass `optical read
   --project`; `dsr merge`; `dsr export` to a cue sheet and to user data;
   `audio compare` of the exported cue with the source (sample-exact after
   the shift); `disc files`/`disc extract` and the files against
   `SHA256SUMS`; the data track cut out of the user data, `ecc verify`, `ecc
   repair` and the repaired image against `session2-ecc.iso`; an `audio rip`
   (`--offset auto` from the drive database, `--read-offset N` to give it)
   compared with the source; a quality scan with its graph.
   `baseline-summary.json` has the key numbers.

The burner writes index 01 only: the INDEX 02 of track 3 is in the truth to
show whether a read-back finds it (it does not, yet).

## DVD±R data

```sh
scripts/hwtest/dvd-data.sh --device SERIAL [--files-mb 1000] [--passes 2]
```

The files mastered with `drivesalvage master` (Joliet, Rock Ridge), RS02
ECC filling the disc, burned (DVD-R: simulated first), then the same
baseline without audio. Blank DVDs are cheap: use them for the harder
damage steps and keep the CD-Rs for the audio tests.

## Scratch protocol

```sh
scripts/hwtest/scratch-step.sh --kit KIT_DIR --step N --label "what was done" \
    --device SERIAL [--passes 4]
```

`KIT_DIR` is the result folder of `enhanced-cd.sh` or `dvd-data.sh`. Each
step goes into `KIT_DIR/scratch/stepNN-...`; `KIT_DIR/scratch/trend.json` and
the table printed at the end put all steps side by side (recovered, agreed
and unrecovered sectors, audio mismatches, intact files, ECC verify and
repair, the quality verdict). Damage the disc a little at a time and run a
step after each round:

0. **Clean**, straight after the burn (an old CD-R may already show a few
   errors: this is the reference).
1. **Fingerprints**: a greasy thumb across the data area.
2. **One radial scratch**, centre to edge (across the track: short
   damage on many revolutions, what CIRC handles best).
3. **Several radial scratches.**
4. **One scratch along the track** (circular, a few centimetres): long
   runs of the same revolution, the hardest case for CIRC.
5. **Fine sandpaper** on a patch of the data area: a bad run on every
   revolution over a band, as in the real test that made `optical read`
   skip bad areas first (docs/RECOVERY.md).

Scratch the clear (read) side only. The label side of a CD carries the
reflective layer directly under the lacquer: a scratch there destroys data
for good and can flake further. A DVD has its data layer in the middle of
the disc, so it takes deeper scratches. Wear eye protection with
sandpaper, and wipe the dust off before reading (a loose particle can
scratch the drive's lens).

## Second drive

```sh
scripts/hwtest/reread.sh --kit KIT_DIR --from KIT_DIR/scratch/stepNN-.../read.dsr \
    --device SERIAL_OF_THE_OTHER_DRIVE
```

The disc in another drive: its own read compared with the truth, then a copy
of the first drive's project completed with `optical recover` in this drive,
compared again (`compare` in the log: what the second drive adds).

## BD speed and retries (opt-in)

```sh
scripts/hwtest/bd-speed.sh --device SERIAL --allow-drive-state [--range 0..200000] \
    [--read-speed 2x] [--retry-speed 1x] [--drive-retries 32]
```

Read-only for the disc, but it changes the drive's volatile settings (read
speed, Read Retry Count), so it needs `--allow-drive-state`; `optical read`
restores them at the end (docs/SAFETY.md) and needs root or CAP_SYS_RAWIO for
them on a real drive. It reads the range at the defaults and again slowly
with the given retries, with a speed-method quality scan of each.

## By hand

- **Archive duplicates**: archive the kit's disc twice (`drivesalvage archive
  run ~/DiscLibrary`, insert it again) and check that the second is found as
  a duplicate (`archive duplicates ~/DiscLibrary`, docs/ARCHIVE.md).
- **Online lookups** (opt-in, they contact public databases): `audio rip
  --accuraterip` and `--names` (MusicBrainz) on a pressed audio CD. The kit's
  generated audio is in neither database, so these need a commercial disc.

## SCSI disks and tapes

`scripts/hwtest/scsi.sh` is the kit for the USB-to-SCSI adapter, SCSI
disks (for example in a 5-bay enclosure) and SCSI tape drives (for
example Tandberg LTO-2 and LTO-4). It never writes to a disk or a tape.

| Step | Command |
|---|---|
| adapter | `scsi.sh adapter`: every SCSI host with its driver (`usb-storage`, `uas`, `aic7xxx`, `sym53c8xx`, `mpt*`), the USB VID:PID and speed, and the devices behind it, from sysfs only (no command sent) |
| disk | `scsi.sh disk --vendor V --product P [--serial S]`: identify (`--type scsi` and auto), logs, `sg_inq`/`sg_vpd`/`sg_readcap`/`sg_logs` as oracles, a read-only surface sample (`--sample N` reads of 1 MiB, O_DIRECT, timed) |
| disk image | add `--image-to DIR`: `image` with SG_IO READ (16), a 30 s command timeout and `--wait-reconnect=300`, into DIR only (new or empty, not on the disk) |
| tape | `scsi.sh tape --vendor V --product P`: `tape identify` (density, cartridge memory, TapeAlert 12h), `sg_inq`, `sg_logs` |
| tape read | add `--read-to DIR [--max-files N] [--rewind]`: `tape read` of one cartridge into DIR (`--rewind` adds `--allow-tape-motion`) |

Guards: the device is found by its sysfs vendor and product (and the VPD
serial with `--serial`), exactly one must match (`--dev` narrows it), a
disk with anything mounted or swapped on it is refused, `scsi_debug` is
accepted only with `--mock` and nothing else then. Without `--run` it is a
dry run that prints the commands. Results: `OUT/scsi-KIND-UTCTIME/` with
one log per step, `steps.jsonl` and `manifest.sha256`.

Order for a new adapter and enclosure: `adapter` (is the HBA or bridge
seen, at which speed, with which LUNs), then `disk` dry runs, then `disk
--run` on each disk, then `--image-to` for a disk worth keeping. For the
tape drives: `tape --run` with an empty drive, then with a cartridge whose
content is known, then `--read-to` with `--max-files 1`, then the whole
cartridge. Check that the cartridge's write-protect tab is set first; the
tool never writes, but the tab protects against everything else.

Tried on `scsi_debug` disks (with injected medium errors) and a
`scsi_debug` tape with `--mock`; not yet on real hardware.

## Real CD test (2026-12-22)

The Enhanced CD kit on real hardware: a CD-R burned by drivesalvage
(session 1 SAO audio, 10 tracks with CD-TEXT; session 2 a TAO ISO with
RS02 ECC), damaged step by step (fingerprint, radial scratches, sanded
rings) and read on two drives: an ASUS BW-16D1HT (SATA) and a Panasonic
UJ272 slim drive in a Buffalo BRXL-PT6U2V USB 2.0 enclosure (USB
`0411:028e`; the enclosure answers INQUIRY with "BUFFALO / Optical Drive",
not the drive's own name). What it showed, and what changed:

- **The burn.** Session 1: SAO, `--multisession`, 16x, CD-TEXT, 171,345
  blocks. Session 2: TAO with `--append-at` and `--ecc`, finalized, 176,757
  blocks. Both burns verified.

- **Read offset.** The UJ272 is +103 samples, as on the public AccurateRip
  list, measured against the ASUS (+6). It is in `db/optical/drives.yaml`,
  matched by its own INQUIRY, by the enclosure's USB id, or (a guess, other
  Buffalo enclosures share the string) by the enclosure's INQUIRY
  (docs/DB.md).
- **Silent concealment.** In a paranoid rip on the UJ272, 6 of 94 wrong
  sectors had no C2 flags and read the same in the test and the copy pass.
  The drive is marked `c2_unreliable`: rips say so and mark tracks
  "unverified" unless AccurateRip matched (docs/AUDIO.md).
- **Lead-out.** The UJ272 does not read into the lead-out, so the overread
  for its +103 offset failed and the last real sector was reported
  unreadable. A failed read past the last track now leaves those samples as
  silence and says so ("lead-out not readable on this drive").
- **ISRC and MCN.** On this CD-R, which has no ISRC recorded, one drive
  reported twelve zeros and the other a placeholder with a zero year and
  designation for every track. Such values, malformed ones and one code on
  several tracks are now treated as absent; the raw value stays in a detail
  field.
- **The USB bridge.** One-sector C2 reads come back cut short, and a medium
  error can come back as a short transfer with GOOD status; the reader
  handles both (db/bridges.yaml, `crates/cli/src/optical/reader.rs`).
- **The system's own probe.** When the damaged disc went in, udev's blkid
  probe read the damaged end of the data session: 121 medium errors at up
  to 27 s each, holding the drive for minutes before a rip could start.
  Commands now wait for it and say so (docs/SAFETY.md, with an optional
  udev rule that keeps blkid off recovery drives).
- **Sanded rings.** With about 2 bad sectors in every 20, every 16-28
  sector chunk of the first sweep failed, so the sweep read nothing. The
  sweep now halves its reads down to 4 sectors before it skips, and the gap
  fill no longer turns to the other edge after every bad sector
  (docs/RECOVERY.md). In the fill, the drive's default retries made 40
  sectors take 65 s, against 5.2 s with `--drive-retries 0`: on a disc
  like this, `--allow-drive-state --drive-retries 0` (or 1) for the first
  passes is much faster.

## USB-SATA bridge and SSD, December 2026

The disk side of drivesalvage, end to end on real hardware the way a user
would run it: a 256 GB SATA SSD (model WXC-R1-256GB, firmware HP3215A2)
behind a JMicron JM20337 USB 2.0 bridge (`152d:2338`, usb-storage, SAT
works, SATA link 1.5 Gb/s, 36-46 MB/s), on an Ubuntu host with ZFS. The
SSD was a scratch disk: it was repartitioned into small test partitions
(1-3 GiB, GPT labels `DSTEST-*`) filled with generated trees of JPEG, PNG,
text and binary files with a SHA-256 manifest, damaged on purpose, and
read back. Every write went through a guard that resolved the disk fresh
by `/dev/disk/by-id` and checked the ATA model, the bridge's USB ids on
the parent, the transport and the size, and aborted otherwise; images and
scratch stayed on a ZFS dataset on the test machine. Third-party tools were
used as black boxes only (smartctl, sha256sum, ntfsundelete, PhotoRec).

TRIM: the kernel sends no discard through this bridge
(`discard_max_bytes` 0), and `fstrim` was not run. Deleted files here
behave as on a disk without TRIM; on an SSD attached directly with TRIM
(online `discard` or a periodic `fstrim`), the blocks of deleted files
often read back as zeros, so expect fewer recoverable deleted files there.
`identify` now says this for a disk behind such a bridge.

| Area | What ran | Result |
|---|---|---|
| Identity | `identify`, `logs`, `diagnose` (root, SAT); `--type scsi`; the app's Drives page | SMART matches `smartctl -d sat`; the bridge splits the ATA model in INQUIRY ("WXC-R1-2" / "56GB") and drivesalvage shows the ATA model; LOG SENSE is refused by the bridge and reported per step |
| Rescue | `image` of a 3 GiB ext4 partition: Ctrl-C at 20 s, resumed twice; whole disk with `--input-position/--size` and `--wait-reconnect`; the app's Disk rescue page (two 20 s runs on the whole disk, stopped and resumed) | `map check` valid; image SHA-256 equals the device's; a finished image is reported finished at once |
| Reconnect | USB disconnect for 8 s during `image --wait-reconnect` (`authorized` 0, then 1 on the bridge) | waited, found the disk again as `/dev/sdc` by its ATA identity, re-ran the checks, resumed and finished at 100 %; the region is identical to the device |
| Safety | source mounted read-only / read-write; output on a file system of the source disk (partition and whole disk); a member of an imported ZFS pool | read-only mount: WARN; read-write mount and outputs on the source: REFUSE (dry run and real run, nothing written); pool member: REFUSE, WARN with `--allow-zfs-member` |
| Lost partitions | an MBR (FAT32, ext4, logical NTFS) and a GPT (exFAT, XFS, btrfs) inside a partition; MBR sector wiped; primary GPT wiped; both GPTs wiped | `parts --search` / `info --search` / `extract --search` find every volume at its exact offset and size and copy its file |
| File systems | ext4, NTFS (ntfs3 and ntfs-3g), exFAT, FAT32, btrfs, XFS, HFS+: 45 files each, 3 deleted | 45/45 live everywhere; deleted 3/3 on ext4, exFAT, FAT32 (8.3 name `_MG_0001.JPG`), btrfs, XFS and NTFS written by ntfs-3g; 0/3 on NTFS written by the kernel's ntfs3 (it clears freed MFT records; `ntfsundelete` finds nothing either); HFS+ deleted files are not searched for (documented) |
| Metadata damage | ext4 primary superblock; NTFS first 4 MFT records; exFAT boot sector; btrfs primary superblock; XFS sector 0; FAT32 first 64 KiB of FAT 1; HFS+ volume header (all zeroed) | 45/45 intact on each after the fixes below |
| ZFS | pool `dstest-zfs` on a partition (`cachefile=none`): dataset, snapshot, 3 files deleted; read while imported, then exported; an image of the member | `zfs info/datasets/ls/extract` from the device and the image: 45/45 live, 48/48 from the snapshot, `ls --history` lists the 3 deleted at txg 10 and one extracted from that txg is identical |
| Android | a super image (ext4 `system_a`, `vendor_a`) written to a partition sparse (img2simg) and raw, read from the device | `android info/files/extract`: 25/25 and 25/25 in both forms; `dump --partition vendor_a` identical to its source |
| md RAID 1 | two partitions, one member failed and removed, then written to and a file deleted | `raid examine` marks the member stale (events 2 < 7) and leaves it out; the degraded array reads whole (47 + the new file; the deleted one gone); the stale member alone gives the older state |
| LVM | a VG on a partition: LV `data` (ext4) and LV `gone` (XFS) removed later | `raid lvm --history` lists 4 metadata copies; `data` 25/25; `gone` read through `--seqno 3`: 25/25 |
| File backup | repository on the SSD (ext4, parity normal), 2 snapshots of 140 files, restore elsewhere; then one 4 KiB block of a pack overwritten on the device | restores identical; `verify --full` finds the damaged pack and chunk and names the affected file, `--repair` fixes it from parity, restores identical again |
| Carving | FAT32 with the tree, boot sectors, both FATs and the root folder zeroed | `disk --search` finds nothing (right); `disc salvage --photorec`: 24/24 JPEG and 8/8 PNG byte-identical (text and binary files have no signature to carve) |
| App, Files page | an image of the 3 GiB ext4 partition rescued from the SSD, through the Disk rescue and Files pages (`gui` test `disk_e2e`) | 141 files intact; the 140 tree files copied out byte-identical |

Fixed on the way (each with a regression test on generated data):

- `image` refused outputs on ZFS or btrfs as unverifiable: the disks are
  now found through the pool's devices (`zpool list -vHP`) or
  `/sys/fs/btrfs`. `image --dry-run` said OK for `--wait-reconnect` on a
  partition that the real run refuses.
- `identify`/`diagnose` did not name the bridge for disks (only for optical
  drives); `identify` now has a Connection line with the bridge and the
  TRIM note; without root it says root is needed.
- The app listed the disk by the bridge's split INQUIRY, called the SSD an
  HDD (usb-storage marks USB disks rotational) and showed no firmware: it
  now uses udev's `ata_id` values.
- FAT: a zeroed first FAT (rescued, but wrong) left 42 of 45 files damaged;
  free links are now taken from the second FAT.
- HFS+: a wiped volume header hid the volume; the alternate header at the
  end is now used to find it.
- A partition reformatted as XFS over an old ext4 was read as ext4 through
  the surviving ext4 backup superblock; primary structures now win over
  backups. `--search` found only FAT, exFAT, NTFS and ext; it now finds XFS,
  btrfs, HFS+, F2FS, EROFS and APFS with their sizes.
- `backup verify` named a damaged file only under the oldest snapshot
  holding it; restoring from a repository mounted read-only failed on the
  lock file.
- PhotoRec ran with every file type enabled: one that PhotoRec keeps off
  carved each 80 KiB of zeros as a file (12,810 files) and only 3 of 24
  JPEGs came back; it now runs with PhotoRec's default types.
- While the USB disk was away, the reconnect scan sent the ATA identify
  ioctl to the host's NVMe system disk, which has exactly the same size
  (refused by the NVMe driver); disks on the other transport are now
  ignored by name.

Seen, not changed: `drivesalvage` does not read the ATA SMART error log
(`smartctl` lists 6 old errors on this SSD); during the USB disconnect 9
reads failed with EIO before the disk node went away and were counted as
read errors (and read again later, so the image was complete); the image
summary prints the capacity twice ("N bytes (N bytes)"). A `.dsvol` whose
members are disks needs root to read; its error now says so.

Not covered: stalls (a bridge that stops answering; the disk was never
failing), the drive-state helper (optical only), TRIM itself.

The SSD afterwards (GPT, 16 partitions from 1 MiB, the rest unpartitioned):

| # | Label | Size | Left on it |
|---|---|---|---|
| 1 | DSTEST-ZFS | 2 GiB | exported pool `dstest-zfs` |
| 2 | DSTEST-IMG | 3 GiB | ext4 `DSIMG`, the 140-file tree and a 1.2 GB random file |
| 3 | DSTEST-PARTS | 1 GiB | inner GPT (exFAT, XFS, btrfs), primary GPT zeroed |
| 4-10 | DSTEST-EXT4 ... DSTEST-HFS | 1 GiB each | ext4, NTFS (ntfs-3g), exFAT, FAT32, btrfs, XFS, HFS+ with the damage in the table above |
| 11 | DSTEST-ANDROID | 2 GiB | raw super image |
| 12, 13 | DSTEST-RAID-A/B | 1 GiB each | former md RAID 1 members, md superblocks zeroed |
| 14 | DSTEST-LVM | 2 GiB | former LVM PV, labels wiped by `pvremove` |
| 15 | DSTEST-FBACKUP | 2 GiB | ext4 with the backup repository (2 snapshots) |
| 16 | DSTEST-SALVAGE | 1 GiB | FAT32 data with its boot sectors, FATs and root folder zeroed |

## Mock mode

```sh
sudo modprobe vhba
DRIVESALVAGE=target/debug/drivesalvage scripts/hwtest/mock.sh --work /tmp/hwmock
```

Starts DSTEST virtual recorders and drives itself (never another drive),
checks every guard (each must refuse with exit 2 and leave no result
folder), burns the Enhanced CD and the DVD on virtual recorders, replays the
saved discs with damage maps (`hwtool.py damagemap`) as scratch steps
(clean, light: the ECC repairs it; heavy: beyond the ECC), re-reads with a
second virtual drive with other damage, and runs the BD kit on a virtual BD.
The virtual drives do not reproduce timing or C2 behaviour: mock mode tests
the kits, not the drive.

Space: a CD kit needs about 2 GB per read (raw project, exports, files), a
DVD kit several times its disc size.
