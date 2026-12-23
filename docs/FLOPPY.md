<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Floppy disks: `drivesalvage floppy`

`drivesalvage floppy` turns a floppy disk capture into a plain sector image
and a GNU ddrescue mapfile, so that `drivesalvage disk files` can read the
files with damage awareness (FAT12 on PC and Atari ST disks is read by
`diskfs`; an Amiga `.adf` is a plain sector image for other tools).
Commodore 1541 disks can also be written as a `.d64` with its error
bytes, Macintosh disks as a DiskCopy 4.2 image with their tag bytes.

The best floppy recoveries come from **flux captures**: a Greaseweazle,
KryoFlux, SuperCard Pro or FluxEngine records the time between magnetic
flux transitions over several revolutions of each track, and the software
decodes them, as many times as needed, with more patience than a floppy
controller has. `floppy` decodes such captures; it also converts sector
images that other tools made (ImageDisk, Teledisk).

```text
drivesalvage floppy info   INPUT [--json] [OPTIONS]
drivesalvage floppy decode INPUT -o OUT.img [--map OUT.map] [--force]
                           [--container raw|d64|dc42]
                           [--error-info auto|always|never]
                           [--json] [--progress text|jsonl|none] [OPTIONS]
drivesalvage floppy map    INPUT [--json] [OPTIONS]
```

`INPUT`, recognised by its contents:

| Input | What it is |
|---|---|
| `disk.scp` | SuperCard Pro flux image (also written by Greaseweazle and others), any number of revolutions, 25 ns or coarser resolution; the checksum is verified (a mismatch is a warning, decoding continues) |
| `dir/` or `dir/track00.0.raw` | KryoFlux stream files, one per track (`trackCC.H.raw`); flux, index and OOB blocks, the device's own sample and index clocks |
| `disk.hfe` | HxC Floppy Emulator bitcell image, v1 (`HXCPICFE`) and v3 (`HXCHFEV3`, with its opcodes) |
| `disk.g64` | Commodore 1541 bit-level image (`GCR-1541`): the raw GCR bits of every track and half track, at its speed zone |
| `disk.imd` | ImageDisk sector image (all record types, cylinder/head maps) |
| `disk.td0` | Teledisk sector image, plain or with "advanced" (LZSS + adaptive Huffman) compression; Teledisk 1.x LZW-compressed images are refused |

The input is only read. Nothing in `floppy` talks to a drive.

## What it does

1. **Clock recovery.** For each flux track, a histogram of the flux
   intervals gives the shortest common interval, from which the cell
   period follows (two cells for MFM, one or two for FM). A software PLL
   then turns the flux into bit cells, following drive speed error and
   wobble within 15 % of nominal and absorbing timing jitter.
2. **Decoding.** Every track is tried as IBM MFM (System/34: PC, Atari ST,
   Amstrad CPC/PCW, MSX, most CP/M), IBM FM (3740: 8" and single density),
   AmigaDOS MFM, Apple II 6-and-2 GCR (DOS 3.3, ProDOS), Apple II 5-and-3
   GCR (DOS 3.2, 13 sectors), Macintosh 400K/800K GCR (also Apple IIgs
   800K) and Commodore 1541 GCR; the one with the most good sectors wins
   (`--format auto`, the default; `--encoding` or `--format NAME` forces
   one). The cell period is measured on every track, so the speed zones
   of the Macintosh (the drive turns at 394 to 590 rpm, the cell stays
   2 us) and of the 1541 (300 rpm, 307.7 down to 250 kbit/s) need no
   setting, and a track written at the wrong zone's speed still reads.
   GCR checks: Commodore header and data XOR checksums, Macintosh address
   checksum and the 24-bit data checksum (strong enough to accept a vote),
   Apple II 5-and-3 address and data checksums. ID and data CRCs (Amiga: header and data checksums) are
   checked (Apple II: the address checksum and the 6-bit data checksum,
   which is too weak to accept a vote on: Apple II sectors are good or
   not, never voted). Bit-cell images (HFE) are decoded the same way,
   including a sector that wraps from the end of the track to its start,
   and also with every two cells taken as one (writers that store FM and
   Apple II tracks at twice their cell rate).
3. **Multi-revolution merge.** Per sector: the first revolution whose CRC
   is good is used. Without one, the copies are voted bit by bit (the
   majority of each bit) and the CRC is checked again: a sector rescued
   this way is **voted**. If the copies differ and the vote fails, the
   sector is **weak** (bits that read differently each time: a fading or
   deliberately weak area) and the number of unstable bits is reported;
   if they agree and the CRC fails, it is **bad**. A sector whose ID was
   found but no data field is **no data**; one the layout expects but
   whose ID never appeared is **missing**.
4. **Layout.** The geometry (cylinders, heads, sectors per track, sector
   size, first sector ID) is inferred from the sectors found and named when
   it is a known format, or given with `--format` or `--geometry`. Sectors
   are placed by the cylinder in their ID, so a 40-track disk captured in
   an 80-track drive (every other physical track blank) comes out right;
   when two physical tracks hold the same sector, the better copy is kept.
5. **Output** (`decode`). `OUT` is the raw image (cylinder by cylinder,
   head by head, sectors in ID order: the layout of `.img`/`.ima`/`.st`/
   `.dsk`/`.adf`). The mapfile (`--map`, default `OUT.map`) marks good and
   voted sectors `+`, every other sector `-` (its bytes are the best vote,
   or zeros when nothing was read) and tracks missing from the input `?`.
   Existing files are not replaced without `--force`; a cancelled decode
   (Ctrl-C) writes nothing.
6. **Containers** (`--container`, or from OUT's extension). `d64`
   (`OUT.d64`, Commodore only): the raw 1541 image (683 or 768 sectors),
   followed, when a sector is not good (`--error-info auto`; `always`,
   `never`), by one error byte per sector: 01 good, 05 data checksum
   error (DOS error 23; also weak), 04 data block not found (22), 02
   header not found (20: missing, also tracks not in the input). `dc42`
   (`OUT.dc42`, `OUT.image`): DiskCopy 4.2 with its 84-byte header (the
   name from OUT, sizes, data and tag checksums, disk encoding and format
   byte) for Macintosh 400K/800K GCR, with the 12 tag bytes of every
   sector, and for 720K/1440K MFM. The mapfile then describes the
   container file: the header and error bytes as good, every sector's
   data and tags with its status.

## Reports

`floppy info` prints the input's details (SCP version, revolutions,
resolution, checksum; KryoFlux clocks and firmware; HFE encoding and bit
rate; IMD/TD0 comment), the format found, totals, and one line per
physical track: encoding, revolutions, RPM (from the index times), data
rate in kbit/s (from the recovered cell period), sectors found, good,
voted, weak, bad, no data and missing. `floppy map` draws the image as
one line per track, one character per sector:

```text
  3.0  +++++++++
  3.1  +++-+v+++
  4.0  ++W++++..

+ good  v voted  W weak  - bad  n no data  . missing  ? not in the input
```

`--json` gives the same as JSON (`report.tracks`, `report.totals`, and
for `map` every sector slot with its status, unstable bits and the
revolution used). `--progress jsonl` streams
`{"type":"progress","progress":{"stage":"decode","done":N,"total":M}}`
per track and ends with `{"type":"result",...}`.

## Formats known by name (`--format`)

| Name | Format |
|---|---|
| `pc-160`, `pc-180`, `pc-320`, `pc-360` | PC 5.25" 40-track, 8/9 sectors, one or two sides |
| `pc-720`, `pc-1200`, `pc-1440`, `pc-1680`, `pc-2880` | PC 3.5"/5.25" DD, HD (also DMF) and ED |
| `atari-st-360`, `atari-st-800`, `atari-st-880` | Atari ST single sided and 10/11 sector formats (the 720K one is `pc-720`) |
| `amstrad-data`, `amstrad-system` | Amstrad CPC (IDs C1-C9 and 41-49) |
| `amiga-dd`, `amiga-hd` | AmigaDOS 880K and 1.76M (`.adf`) |
| `apple2-dos`, `apple2-prodos` | Apple II 140K, 35 x 16 x 256, in DOS 3.3 order (`.do`/`.dsk`, the default for Apple II) or ProDOS order (`.po`) |
| `apple2-dos32` | Apple II DOS 3.2 116K, 35 x 13 x 256 (5-and-3), sectors in number order (`.d13`) |
| `c64-1541`, `c64-1541-40` | Commodore 1541, 35 or 40 tracks of 21/19/18/17 x 256 (`.d64`) |
| `mac-400`, `mac-800` | Macintosh 400K (one side) and 800K (two sides, also Apple IIgs 800K), 80 tracks of 12 to 8 x 512 plus 12 tag bytes |
| `ibm-3740`, `ibm-3740-ds` | 8" single density, 26 x 128 bytes |
| `acorn-dfs-40`, `acorn-dfs-80` | Acorn DFS (FM, 10 x 256, sectors from 0) |

Any other IBM layout: `--geometry C/H/S/SIZE[/FIRST]`, for example
`--geometry 80/2/5/1024` (PC-98 and some CP/M formats) or
`--geometry 40/1/16/256/0`.

## Testing

- **Synthetic disks.** `drivesalvage_flux::synth` encodes sector data as
  MFM, FM or Amiga cells, turns cells into flux with speed error (1.5 %),
  slow wobble (2 %), timing jitter (8 % of a cell) and weak areas that
  read randomly every revolution, and writes SCP, KryoFlux, HFE, IMD and
  TD0 files. The tests check `decode(encode(x)) == x` byte for byte for PC
  1.44M (SCP), 720K with damage (bad CRC, weak bytes, missing data field,
  damaged ID, a sector that is wrong in one revolution only, a sector with
  a different bit error in each of three revolutions that only voting
  recovers, an untried track), Apple II DOS 3.3 and ProDOS order with a
  bad checksum, Amiga 880K from a KryoFlux folder (tracks
  not index-aligned, a bad checksum), 8" FM from HFE, an Amstrad CPC disk
  whose sector wraps across the end of an HFE track, a 360K disk captured
  in an 80-track 360 rpm drive, IMD and TD0 (plain and compressed) with
  bad, deleted and missing sectors.
- **GCR.** The synthesizer also writes Commodore 1541, Macintosh and
  Apple II 5-and-3 tracks and G64 files. Tests: a 35-track 1541 disk in
  SCP at its four zone rates with 1.5 % speed error, a bad data checksum,
  a missing data block, a damaged header, a weak sector, a sector bad in
  one revolution only and a track written at the wrong zone's speed,
  then written as D64 with the right error bytes; a 40-track G64 with
  tracks rotated so a sector wraps; a Macintosh 800K disk in SCP at the
  five zone speeds with random tag bytes, a bad checksum, a sector with a
  different bit error in each of three revolutions (voted back), a
  missing data field and a track at the wrong zone speed, then written as
  DiskCopy 4.2 (header, checksums, map); a 400K disk from HFE; a DOS 3.2
  disk with a physical skew and a bad sector; random and damaged GCR
  cells and fuzzed G64 files.
- **Hostile input.** Every reader gets truncated, bit-flipped and random
  files; errors are reported, nothing panics, and memory is bounded (file
  size caps, at most 16 M flux transitions and 48 M cells per track, a
  64 MiB image and 64 MiB of Teledisk decompression).
- **Oracle.** Greaseweazle's `gw convert` (run as a black box, offline,
  no device) makes SCP, HFE v1, HFE v3 and KryoFlux files from random
  sector images (PC 1.44M, 1.2M, 720K, 360K, Atari ST 720K, Amiga 880K,
  Acorn DFS and DEC RX01 in FM, Apple II DOS 3.3 and ProDOS, Commodore
  1541 40-track, Macintosh 400K and 800K: 52 cases); `floppy` must give
  the original image back byte for byte, with the format inferred. In
  the other direction `gw convert` reads the SCP, HFE and KryoFlux files
  our synthesizer writes (PC 1.44M, Amiga, Commodore 1541, Macintosh
  800K) and must give the source image. See `crates/flux/tests/oracle.sh` and `tests/oracle.rs`.
- **End to end.** A FAT12 1.44M image made with `mkfs.fat` and `mcopy`,
  turned into SCP by `gw convert`: `floppy decode` gives the identical
  image. With 400 flux intervals of one track scrambled (and the SCP
  checksum therefore wrong, reported as a warning), one sector is
  missing, the mapfile marks its 512 bytes bad, and `disk files` lists
  the one file that used it as damaged (512 B unreadable) and the other
  five as intact.

## Limits

- No live capture: reading a drive needs a flux device; capture with its
  own tool (`gw read`, KryoFlux DTC, the SuperCard Pro software) and
  decode the file here. The Greaseweazle USB protocol is not implemented
  (it is documented only in Greaseweazle's own source code).
- Apple II 5-and-3 (DOS 3.2) follows *Beneath Apple DOS* figure 3.18,
  which shows the five primary and three secondary areas but not the
  order inside an area: we take bytes 5k..5k+4 as entry k of every area
  and put the 256th byte's bits in the last value of each. No 13-sector
  disk, image or tool was available to confirm this, so the sector
  checks (which do not depend on it) are certain and the byte order
  within a sector is not; the 13-sector physical skew is not documented
  either (images are written in sector number order).
- Commodore: the disk ID of every header is not compared (DOS error 29
  is never reported), a header with a bad checksum counts as not found
  (error 20, not 27), 42-track disks are read as far as track 40 of the
  D64 (tracks 41-42 are extra sectors), G64 speed maps (per-byte zones)
  are not applied, and double-sided `GCR-1571` images are refused. 1571
  and 1581 disks are not decoded.
- Macintosh: the tag bytes are kept (DiskCopy 4.2) but not checked;
  Lisa and other variants of the format byte are read like Macintosh
  disks. DiskCopy 4.2 images are written, not read as input.
- Other non-IBM formats (Victor 9000, Brother, Micropolis, hard-sectored
  disks) are not decoded.
- Copy protection is not analysed or reproduced: long tracks, duplicate
  sector IDs (reported as `conflicting` in JSON when good copies differ)
  and weak bits are reported, not preserved; the output is a plain sector
  image.
- HFE v3 opcodes are read as observed in files written by Greaseweazle
  (the opcode byte order is not stated in the HFE document); HFE v2 is
  refused.
- Teledisk method-2 runs with a pattern code above 1 are read as patterns
  of 2^n bytes; the public notes are unclear there, and images seen in
  practice use two-byte patterns.
