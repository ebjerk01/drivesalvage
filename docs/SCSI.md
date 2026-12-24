<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# SCSI disks

Native SCSI disks (parallel SCSI, SAS, Fibre Channel, USB-to-SCSI
adapters) are a device type of their own, next to ATA and NVMe. They are
identified, their logs read and they are imaged with read-only commands
from SPC-4 and SBC-3, each on the compile-time allow-list in
`crates/transport/src/allow_scsi.rs` ([SAFETY.md](SAFETY.md#scsi-disks-and-tapes)).

| Command | What it does |
|---|---|
| `identify DEV --type scsi` | INQUIRY, VPD pages, READ CAPACITY, the transport path, and the ATA identity when an ATA disk sits behind a SAT layer |
| `logs DEV --type scsi` | LOG SENSE pages, the grown defect count, a health verdict |
| `identify DEV` / `logs DEV` | the type is detected (below) |
| `image DEV ...` | as for any block device; SCSI sense is explained in the notes |

`DEV` is the disk's `/dev/sdX` (or its `/dev/sgN`). Root, or read access to
the node, is needed for SG_IO.

## Detection

Without `--type`, an `sd`/`sg` node is classified with a few commands:

1. INQUIRY. Not a disk (a tape, an enclosure, a changer): SCSI.
2. VPD page 00h (skipped when the INQUIRY vendor is `ATA`, as libata
   reports it).
3. ATA IDENTIFY DEVICE through ATA PASS-THROUGH (16), once. It answers: the
   ATA path (SMART, ATA logs). It is refused: SCSI.

Step 3 is always tried, because the hints are unreliable in both
directions: the kernel's `scsi_debug` lists VPD 89h (ATA Information) but
takes no ATA command, and USB bridges such as the JMicron JM20337 pass ATA
commands while announcing no SAT layer at all. `identify --type scsi` makes
the same probe and says which identity it used and why:

- `scsi`: a native SCSI disk (the probe was refused).
- `scsi+sat`: an ATA disk behind a SAT layer. The ATA model, serial and
  firmware are the disk's own; INQUIRY and VPD 80h/83h may describe the
  bridge. Many bridges cut the ATA model into the 8-byte vendor and 16-byte
  product fields (for example `EXAMPLE-` + `SSD-512GB` for `EXAMPLE-SSD-512GB`); that split is
  named when it is seen.

## identify

- Standard INQUIRY: peripheral type, SPC version, vendor, product,
  revision, protection, multi-port, command queuing.
- VPD 00h (supported pages), 80h (unit serial number), 83h (device
  identification: the logical unit's NAA/EUI-64/SCSI name as its WWN, the
  target ports), 89h (ATA information, SAT), B0h (block limits) and B1h
  (rotation rate, form factor, zoned). Only pages the disk lists are read.
- READ CAPACITY (10), and (16) when the disk is larger than 2 TiB or claims
  SPC-3 or later: blocks, block length, protection type and intervals, the
  logical-per-physical exponent (512e disks), the lowest aligned LBA,
  thin-provisioning flags.
- The transport path from sysfs: H:C:T:L, the SCSI host and its driver
  (`usb-storage`, `uas`, `mpt3sas`, `aic7xxx`, `sym53c8xx`, `megaraid_sas`,
  ...), the bus that implies (USB, SAS/RAID HBA, parallel SCSI, virtual),
  for USB the bridge's VID:PID, name and link speed, for SAS the SAS address.

`--json` gives all of it; the text form is for people.

## logs and health

LOG SENSE page 00h first, then only the listed pages among: 02h/03h/05h
(write/read/verify error counters), 06h (non-medium errors), 0Dh
(temperature), 0Eh (start-stop cycles, manufacture date), 10h (self-test
results), 11h (SSD endurance used), 15h (background scan results: read
header-first, then whole), 2Fh (informational exceptions). Then READ DEFECT
DATA (10), or (12), asks for the grown defect list header only: the count,
not the list. It is not sent through a SAT layer, which does not translate
it (the ATA reallocated sector count is the equivalent).

No self-test, background scan or log reset is ever started; LOG SENSE is
sent with PC=01b (cumulative values) and SP=0 (no save).

The verdict:

| Verdict | When |
|---|---|
| failing | failure predicted (2Fh, ASC 5Dh); the last self-test failed; 100 or more grown defects or uncorrected errors; background scan entries that could not be reassigned; endurance 100% used |
| watch | any grown defect or uncorrected error; another informational exception; endurance 90% used or more; above 60 C |
| good | something was read and nothing above applies |
| unknown | nothing could be read |

Through a SAT layer the SCSI pages only summarise the ATA SMART data, and a
note says to use `logs --type ata`. A USB bridge often takes no LOG SENSE
at all.

## Imaging

`image` reads a SCSI disk like any block device (`--allow-device-source`
and the other pre-flight checks apply). Three read paths:

- **read(2)** (default): through the page cache. On a medium error the
  kernel fails a whole page-cache folio (up to 64 KiB on Linux 7.0) around
  the bad sector, so the map marks up to 64 KiB bad for a few bad sectors.
- **`--idirect`**: `O_DIRECT`, sector-exact.
- **`--command-timeout MS`**: SCSI READ (16) through SG_IO with our own
  timeout, sector-exact, and the sense of every failure explained: the
  failing LBA (when the INFORMATION field lies inside the command; some
  devices report a fixed value there, which is then ignored), what the
  sense key means for a rescue, and counts of medium errors, recovered
  errors and retries in the run's notes. ABORTED COMMAND and UNIT
  ATTENTION (reset) are retried once; NOT READY / medium not present means
  the disk went away; ILLEGAL REQUEST stops the run.

Example note:

```
Note: SG_IO reads: 747 READ (16) commands, 0 timed out after 5000 ms, 0 retried after a reset, 0 retried after ABORTED COMMAND, 4 medium errors, 0 recovered errors
Note: last sense: medium error in LBA 1002-1002 (...): unrecovered read error. That area of the medium could not be read; a rescue skips it and comes back to it in later passes [MEDIUM ERROR 3h, ASC/ASCQ 11h/00h]
```

### A disk that goes away

With `--wait-reconnect`, a SCSI disk that drops off the bus (an HBA or
bridge reset) and comes back under another node is found again by its
identity: INQUIRY vendor and product, the VPD 80h serial, the VPD 83h
logical unit designators and the READ CAPACITY size. A disk that answers
ATA IDENTIFY keeps the ATA identity. Other disks of the same size are
asked who they are and left alone when they differ; a disk with neither a
serial nor a designator cannot be told apart and `--wait-reconnect` is
refused for it up front.

## Several disks: enclosures and multi-LUN targets

Every logical unit is its own `sd` node with its own H:C:T:L; the Drives
view lists each with its kind (`SCSI hard disk`, `SCSI SSD`), the bus
(`SCSI/SAS` behind an HBA or parallel SCSI host) and the one-line transport
path, and shows the SCSI health verdict. Tested with `scsi_debug`
`num_tgts=2 max_luns=2` (four units on one host).

## Tests

- Parsers (`crates/core/src/scsi/`): unit tests from SPC-4/SBC-3 layouts
  and bounded fuzzing of every parser (truncation, bit flips, hostile
  lengths).
- Allow-list: every entry cited; listed reads pass; dangerous CDBs refused
  before I/O under every policy; 20 000 random CDBs.
- `identify`/`logs`/detection against a simulated disk (mock transport).
- `scripts/vtest/scsitest.sh`: the kernel's `scsi_debug` (four units, 4 KiB
  physical blocks, four injected medium errors), compared with `sg_inq`,
  `sg_vpd`, `sg_readcap`, `sg_logs` and `smartctl`; imaging through all
  three paths; the disk deleted and rescanned mid-run and found again.
- Read-only on a real JMicron JM20337 USB bridge with a SATA SSD: INQUIRY,
  VPD, READ CAPACITY and ATA IDENTIFY matched `sg_inq`, `sg_vpd`,
  `sg_readcap` and `smartctl -d sat -i`. That bridge takes no LOG SENSE
  (`logs --type scsi` reports it per step). The disk campaign on the same
  bridge (imaging, a USB disconnect with `--wait-reconnect`, file systems,
  RAID, LVM, ZFS): [HWTEST.md](HWTEST.md#usb-sata-bridge-and-ssd-december-2026).

Not yet run on a native SCSI or SAS disk; see [HWTEST.md](HWTEST.md#scsi-disks-and-tapes).

# Tapes

`drivesalvage tape` reads SCSI tape drives (LTO, DDS, DLT, AIT, ...). It is
unrelated to `drivesalvage dv`, which captures camcorder tapes over
FireWire. The drive is given by its non-rewinding node `/dev/nstN` or its
`/dev/sgN`; the rewinding `/dev/stN` is refused, because closing it rewinds
the tape.

| Command | What it does |
|---|---|
| `tape identify DEV` | drive and cartridge: INQUIRY/VPD, block limits, density, block size, compression, densities, position, cartridge memory, TapeAlert |
| `tape read DEV OUTDIR` | every tape file from the current position into its own image, with a map and a report |
| `tape rewind/load/unload DEV --allow-tape-motion` | move the tape |

Also in the app: **Data tapes & archives → Read a tape** lists the tape
drives, identifies the selected one (TapeAlert from log page 12h only),
reads the tape as a logged job with live counts and opens each tape file
in the Archives tab; rewind, load and unload (and rewind first) need the
page's **Allow tape motion** switch, off by default
(`appcore::datatape`; [GUI.md](GUI.md)).

## identify

- INQUIRY, VPD 80h (serial) and 83h (WWN).
- TEST UNIT READY: ready, or why not (no cartridge, becoming ready).
- READ BLOCK LIMITS; MODE SENSE (6): density code (LTO-1 to LTO-9 named),
  block size (0 = variable), write protect, buffered mode, the data
  compression page.
- REPORT DENSITY SUPPORT for the drive and for the loaded cartridge.
- READ POSITION.
- The cartridge memory (MAM, READ ATTRIBUTE): manufacturer, serial, load
  count, lifetime bytes written and read, and the rest by name.
- TapeAlert from log page 12h. Page 2Eh clears the flags when it is read,
  so it is read only with `--allow-drive-state` (and the report says the
  flags were cleared).

## read

```
drivesalvage tape read /dev/nst0 /media/rescue/tape1 [--rewind --allow-tape-motion]
```

- Reads from the current position (a note says when that is not the
  beginning of the tape); `--rewind --allow-tape-motion` rewinds first.
- Each tape file goes to `OUTDIR/file-0000.bin`, `file-0001.bin`, ...,
  byte for byte. OUTDIR must be new or empty.
- Variable blocks are read one per READ (6), with a buffer of the drive's
  largest block (at most 16 MiB; `--buffer` sets it). A block longer than
  the buffer is kept truncated and recorded. A fixed block size in the mode
  is read in fixed mode (many blocks per command) unless `--variable`.
- A MEDIUM ERROR (or ABORTED COMMAND) is retried while READ POSITION shows
  the tape has not moved (`--retries`, default 2); then the block is spaced
  over with SPACE forward, and recorded in the map with its position and
  the sense explained. A drive that already stands after the failed block
  is not spaced. After `--max-errors` (default 10) bad blocks in a row, the
  rest of the file is spaced over to the next filemark.
- It stops at the end of the recorded data (BLANK CHECK), the end of the
  medium, two filemarks in a row (an empty file between them), `--max-files`,
  Ctrl-C, a reset (UNIT ATTENTION: the position would be lost) or a
  hardware error, and always writes the map and report. The exit status is 1
  when it stopped on an error.
- The start of every file is classified: tar (v7, POSIX ustar, GNU, pax),
  cpio (binary, odc, newc, crc), BSD/Linux dump, LTFS (VOL1 label, XML label
  and index), ANSI/IBM labels, Microsoft Tape Format (NTBackup),
  gzip/bzip2/xz/zstd, all zeros, else unknown. Nothing is extracted; the
  images open with the usual tools (`tar -tvf file-0000.bin`).

`OUTDIR/tape.map` (tab-separated):

```
# file	first_object	blocks	bytes	block_sizes	bad	format	ended_by
0	0	37	378880	10240x37	0	tar (GNU)	filemark
1	38	6	378880	51200x1,65536x5	0	tar (POSIX pax)	filemark
# bad blocks: file	block_in_file	object	action	what
bad	2	17	57	spaced over after 2 retries	medium error ...
# end: end of the recorded data (BLANK CHECK)
```

`OUTDIR/report.json` has the same with the drive, the read mode and the
start and end positions.

LTFS cartridges are two partitions; `tape read` reads the partition the
tape is in (LOCATE between partitions is not on the allow-list).

When the files are tar, cpio, LTFS or Microsoft Tape Format (NTBackup,
Backup Exec), the summary points to `drivesalvage unpack`, which reads the
folder with its bad blocks as holes. For MTF it lists and extracts every
backup set on the tape; a backup spanning several tapes is read with
`--next` for each further tape's folder
([UNPACK.md](UNPACK.md#microsoft-tape-format-ntbackup-backup-exec)).

## Tests

- Unit tests on a simulated drive: files and filemarks, the end of data,
  bad blocks that recover on a retry, that the failed READ passes, and that
  must be spaced over, many bad blocks, an overlength block, two filemarks,
  `--max-files`, refusals; only read commands are sent unless motion is
  allowed; TapeAlert 2Eh only with consent.
- `scripts/vtest/tapetest.sh` on a `scsi_debug` tape (`ptype=1`), with
  content written by the test through `st`: the images through `/dev/nstN`
  and `/dev/sgN` are byte-identical to `dd` reading the same tape, with the
  block sizes and lengths written. `scsi_debug` keeps only the first 4
  bytes of a tape block, so contents and format detection are checked by
  the unit tests, and it has no cartridge memory or REPORT DENSITY SUPPORT.
- `scripts/vtest/guitapetest.sh`: the same simulated tape read through
  the desktop app's Data tapes & archives page (`tests/tape_e2e.rs`).
- Not yet run on a real tape drive; see [HWTEST.md](HWTEST.md#scsi-disks-and-tapes).
