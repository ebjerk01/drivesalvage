<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Disc image formats

`drivesalvage inspect`, `convert`, `disc files` / `disc extract` and the
virtual drive (`vdrive`) all open images through `drivesalvage-formats`. Every
format is read into the same layout model (sessions, tracks, indexes, stored
and unstored gaps, subchannel, TOC, CD-TEXT), so any readable format can be
converted into any writable one, and every conversion lists what it drops,
generates or changes.

## CHD, MDS/MDF, NRG and CDI

| Format | Extension | Read | Write | Notes |
|---|---|---|---|---|
| MAME CHD, CD-ROM | `.chd` | v5 (v3/v4 accepted, untested) | v5 (`--to chd` / `chd-cd`) | CHT2, CHTR and CHCD track metadata; subchannel (RW_RAW) |
| MAME CHD, DVD-ROM | `.chd` | v5 | v5 (`--to chd` / `chd-dvd`) | 2048-byte sectors, `DVD ` metadata |
| Alcohol 120% | `.mds` + `.mdf` | MDS v1 | MDS v1.3 (`--to mds`) | opening the `.mdf` finds the `.mds` beside it |
| Nero | `.nrg` | v1 (`NERO`) and v2 (`NER5`) footers, DAO and TAO | v2, single-session DAO (`--to nrg`) | |
| DiscJuggler | `.cdi` | the psx-spx footer layout | no | tested with v3.5-style footers |
| Alcohol / Daemon Tools MDX | `.mdx` | refused | no | no public format documentation |
| BlindWrite | `.b5t`, `.b6t` | refused | no | no public format documentation |

Files with another extension are recognised by content: `MComprHD` (CHD),
`MEDIA DESCRIPTOR` (MDS) and an NRG footer.

### CHD

- **Read.** The hunk map and every codec chdman uses for CDs and DVDs: zlib,
  LZMA, Huffman, FLAC and the CD variants (`cdzl`, `cdlz`, `cdfl`, `cdzs`), and
  uncompressed hunks. Audio is stored big-endian in a CHD and is returned in the
  usual little-endian order. A hunk that does not decompress or fails its CRC
  makes its sectors *missing*; the rest of the image still reads.
- **Verify.** `inspect --verify` decompresses every hunk and recomputes the data
  SHA-1 and the overall SHA-1 (data and metadata), as `chdman verify` does, and
  exits 1 on a mismatch.
- **Write.** CD CHDs get one CHT2 entry per track, tracks padded to a multiple
  of 4 frames, and the CD codecs (CD LZMA, CD zlib, CD FLAC); DVD CHDs get the
  `DVD ` entry and 4 KiB hunks. `--to chd` chooses DVD for a single 2048-byte
  data track or anything larger than a CD, CD otherwise.
- **What a CD CHD drops.** CHD keeps only the track list: catalog, ISRC, track
  flags (DCP, pre-emphasis, 4-channel, SCMS), CD-TEXT, raw TOC entries beyond
  the standard ones and the session structure (several sessions become one) are
  reported as dropped. A pregap that no file stores is recorded as an unstored
  pregap (as chdman does), not as data. A stored pregap of track 1 before LBA 0
  is dropped and reported.
- **Not supported.** CHDs with a parent (refused), GD-ROM CHDs (`CHGD`), hard
  disk and LaserDisc CHDs, and AV CHDs: these are refused with a message.

### MDS/MDF

- **Read.** Sessions, tracks with mode and sector size (2048, 2336, 2352, and
  2352 + 96 bytes of raw interleaved subchannel), index 0 and 1 lengths, the
  lead-in points A0 to A2, and the MDF file name (`*.mdf` = the MDS name).
  A track's pregap counts as stored when the MDF holds it right before the
  track's data; otherwise it is an unstored gap.
- **Write.** One MDF with all tracks as 2352-byte sectors, or 2448-byte sectors
  when the source has subchannel. The MDS describes one session per source
  session.
- **What it drops.** Catalog, ISRC, CD-TEXT and SCMS flags (MDS v1 has no place
  for them), raw TOC entries beyond the standard ones.
- **Protection data (grey, opt-in).** An MDS may carry a "DPM"/read-error block
  recorded by the imaging software. It is kept as evidence: `inspect` shows its
  kind, size and recorded read-error LBAs. `convert` copies it to an MDS output
  only with `--keep-protection-data`; it is never generated, interpreted or
  sent to a drive, and without the flag the conversion reports it as dropped.
- **MDS version 2** (Alcohol 2.x / Daemon Tools) is refused: it is not publicly
  documented.

### NRG

- **Read.** `CUES`/`CUEX` cue entries, `DAOI`/`DAOX` (disc at once) and
  `TINF`/`ETNF`/`ETN2` (track at once) track tables, `SINF` sessions, `CDTX`
  CD-TEXT, the disc type. Sector sizes 2048, 2336, 2352 and 2352 + 96.
- **Write.** Version 2 (`NER5`), one session, disc at once: `CUEX`, `DAOX`,
  `CDTX`, `END!`. An NRG stores the disc from 00:00:00, so track 1's 150-sector
  pregap is written as generated silence or empty data sectors (reported).
- **What it drops.** Subchannel (the NRG subchannel modes are not publicly
  documented), cue-sheet text fields (`TITLE`, `PERFORMER` outside CD-TEXT),
  SCMS flags, raw TOC entries beyond the standard ones. Several sessions are
  refused: use CCD, MDS or CUE.

### CDI

- **Read.** The footer layout psx-spx describes: sessions, tracks, pregaps, sector sizes 2048,
  2336, 2352, 2352 + 16 (P and Q) and 2352 + 96, ISRC, catalog, CD-TEXT of the
  disc. Sectors before LBA 0 (track 1's stored pregap) are skipped with a note.
  Tracks with a per-track CD-TEXT block are refused (that block's layout is not
  documented).

### Data tracks: `disc files` and `disc extract`

`disc files` and `disc extract` read `.cue`, `.ccd`, `.chd`, `.mds`/`.mdf`,
`.nrg` and `.cdi` images directly: the 2048 user bytes of each data sector are
presented at LBA × 2048, and audio tracks, unstored gaps and sectors no file
stores are treated as unreadable (files there are reported as damaged).
`--map` and `--offset` apply only to plain images of 2048-byte sectors.

### Testing

- Round trips (write, read back, compare every sector, subchannel and track
  field) for CHD (CD with and without subchannel, DVD), MDS and NRG, and a
  damaged-hunk CHD; hostile-input tests (truncated, bit-flipped and random
  files) for every parser; `crates/formats/tests/formats_a.rs`.
- Black-box oracles, `crates/formats/tests/oracle/formats-a-oracle.sh`:
  chdman 0.285 reads and verifies our CHDs (`verify`, `extractcd`,
  `extractdvd`, `extractraw`) and our reader reads chdman's (`createcd`,
  `createdvd`), bit-exact, with the same data and overall SHA-1s and the same
  CHT2 text. CDEmu 3.2 (libMirage 3.2.10) loads our MDS, NRG and a CDI fixture
  and its TOC and READ CD sectors match ours. CDEmu has no CHD parser.
- Known difference: CDEmu presents the pregap of MDS tracks after the first as
  zeros, with its own Q subchannel, even when the MDF holds it; we return the
  stored bytes and subchannel.
- NRG files we write store track 1's pregap from 00:00:00 and an index 00
  entry for every track: CDEmu misplaces the tracks of an NRG without them.

### Provenance

Written from public descriptions only: the psx-spx "CDROM Disk Images"
chapters (MDS/MDF, NRG, CDI, CHD track metadata, subchannel layouts) and the
documentation of the `chd` crate (BSD-3-Clause, pure Rust, used for the CHD
container and codecs). chdman and CDEmu were used as black-box oracles; their
source was not read. MDX, BlindWrite B5T/B6T and MDS v2 are documented only in
third-party source code and are therefore not implemented.

## Containers, Apple images, virtual disks and redumper dumps (formats-b)

These formats hold a plain image (a disc image or a disk image) inside a
container. drivesalvage recognises them by their **signature**, never by the file
name, and decodes them on the fly, read-only. Every command that reads an image
(`inspect`, `convert`, `hash`, `verify`, `disc files`, `disc extract`,
`vdrive probe`, the app) therefore sees the plain image they hold.

| Format | Read | Variants | Not supported (reported as such) |
|---|---|---|---|
| Apple UDIF `.dmg` | yes | stored, zero, ADC (UDCO), zlib (UDZO), bzip2 (UDBZ), LZFSE (ULFO), LZMA (ULMO) chunks; CRC32 checks | encrypted images ("encrypted, not supported"), segmented images (`.dmgpart`), old images without an XML property list |
| Apple `.cdr` (CD/DVD master) | yes | a plain image of 2048-byte sectors, read like an ISO | |
| Microsoft VHD | yes | fixed, dynamic, differencing (parent found through the locators or beside the child, its unique ID checked) | |
| Microsoft VHDX | yes | fixed, dynamic, differencing (parent matched by its data write GUID), 512/4096-byte sectors | a log that was never applied (the file was not closed cleanly): replay it on a copy first, e.g. `qemu-img check -r all COPY.vhdx` |
| UltraISO `.isz` | as published (unconfirmed, see below) | stored, zero, zlib and bzip2 chunks | password-protected images ("encrypted, not supported": the key derivation is not published), segmented images (`.i01`...), chunk tables encoded in ways the published specification does not describe |
| PowerISO `.daa` | no | | only a partial public description exists (version 0x100); the rest is known only from other tools' source code, which this clean-room project does not read |
| MagicISO `.uif` | no | | no public documentation; known only from source code |
| AaruFormat `.aaruf` / `.aif` | yes, versions 1 and 2 (see [AaruFormat](#aaruformat-formats-c)) | uncompressed, LZMA, FLAC, Zstandard blocks; DDT v1, DDT2 with one or two levels; CDs as raw sectors with their tracks; other media as their user data | Mode 2 sectors stored without their subheader (refused when read); subchannel, tags, flux and negative/overflow sectors are not exported (noted); unknown incompatible feature bits; more than two DDT levels |
| QEMU qcow2 | yes | versions 2 and 3; zero clusters; extended L2 entries (subclusters); compressed clusters (deflate and Zstandard); backing files (qcow2, raw or any container here, found beside the image); internal snapshots listed (the current state is read) | encrypted images (AES or LUKS: detected and refused, never decrypted); an external data file |
| VMware VMDK | yes | `monolithicSparse`, `streamOptimized` (zlib grains, footer grain directory), `monolithicFlat`, `twoGbMaxExtentSparse` / `twoGbMaxExtentFlat` (open the descriptor `.vmdk`), `ZERO` and `NOACCESS` extents, differencing disks through `parentFileNameHint` | ESXi `vmfsSparse` (COWD) and `seSparse` snapshots, raw device mappings |
| VirtualBox VDI | yes | version 1.1: dynamic, fixed; differencing and undo images, whose parent is the `.vdi` beside them with the matching UUID (without it the child's own blocks are read and a note says the rest reads as zeros) | the pre-1.1 header |
| EWF / EnCase `.E01` (and SMART `.S01`) | yes | one or more segments (`.E01`...`.E99`, `.EAA`...), zlib and stored chunks with their Adler-32, `table2` used when a table is damaged, case data (case number, examiner, notes...) shown, `error2` acquisition errors listed as notes, the stored MD5/SHA-1 verified by `inspect --verify` | EWF2 `.Ex01`, logical evidence files `.L01` / `.Lx01`; a damaged chunk is a read error naming its bytes (never silently zeros) |
| redumper dump | import to BIN/CUE | `.scram` + `.subcode` (or a raw `.toc`) | `.state` is not used (its values are not documented) |

### How a container is shown

`inspect IMAGE` prints a **Container** section first: the type and variant,
stored and decoded size, and format facts (virtual size, block size, blocks
allocated, partitions and chunk types, parents of a differencing disk). Below it
comes the usual disc layout of the decoded image: one track of raw 2352-byte
sectors when it starts with a CD sync pattern, otherwise one data track of
2048-byte sectors (as for an ISO file). A virtual hard disk is shown the same
way, with a note.

`inspect IMAGE --verify` also decodes the whole container once and checks the
checksums it stores (DMG: the CRC32 of each partition and of the data fork; E01:
the MD5 and SHA-1 of the media and every chunk's Adler-32; VHD and VHDX header
checksums are checked whenever the file is opened). A chunk that
does not decode, or a checksum that does not match, exits with status 1.

With `--json` the container section is a `container` object beside `result`.

### Getting the plain image out

```
drivesalvage convert disk.vhdx disk.raw            # by the .raw extension
drivesalvage convert image.dmg image.img --to raw   # explicitly
drivesalvage convert image.isz image.iso            # as a disc image (ISO)
drivesalvage convert image.dmg image.cue            # or BIN/CUE, CCD
```

`--to raw` writes the decoded bytes exactly. The usual conversion rules apply:
the output is written to a temporary file and renamed when complete, an
existing file is replaced only with `--force`, and an output may never be an
input (a differencing disk's parents count as inputs). `--progress
text|jsonl|none` reports progress; Ctrl-C stops and keeps nothing.

### Safety against hostile files

Every table size (block maps, chunk lists, property lists, metadata) is checked
against the file size and a fixed cap (256 MiB) before anything is allocated;
a compressed chunk may expand to at most 64 MiB and must expand to exactly its
declared size; declared disk sizes above the format's limit (VHD 2040 GiB, VHDX
64 TiB, DMG 1 PiB) are refused; chains of differencing disks stop at 16 levels.
Every parser is tested with truncated files, bit flips and huge declared sizes.

### redumper dumps

```
drivesalvage redumper import dumps/game.scram -o out/game.cue
```

reads `game.scram` (every sector as 2352 bytes, data still scrambled, from LBA
-45150, the drive's read offset already corrected) and `game.subcode` (raw P-W
subchannel per sector), and writes redump-style BIN/CUE:

- The track layout (tracks, index 00/01 and further indexes, CONTROL flags,
  sessions, lead-out) comes from the subchannel Q frames whose CRC is good; a
  change of track or index counts only when the next good frame agrees. Without
  a `.subcode`, a `.toc` file that is a raw READ TOC response is used for the
  track starts (pregaps are then unknown).
- The **write offset** is measured: a data sector's sync pattern is not
  scrambled, so its position in `.scram` against the address in its descrambled
  header gives the offset (the value most sectors agree on). An audio-only disc
  has nothing to measure it by: give `--write-offset SAMPLES` if it is known,
  otherwise 0 is used and said so.
- One BIN per track (`NAME (Track N).bin`, or `NAME.bin` for one track), from
  its index 00 (track 1 from LBA 0) to the next track's first sector or the
  session's lead-out. Data sectors are descrambled; a data sector without a sync
  pattern (unread or damaged) is written as found and counted, and the command
  exits 1.

The result can be checked with `inspect --verify` (EDC/ECC of every data sector)
and `verify --dat` (see [VERIFY.md](VERIFY.md)).

### Sources and oracles

Written from public documentation only (see each module's provenance header):
the Microsoft VHD Image Format Specification 1.0 and [MS-VHDX], public UDIF
descriptions (Jonathan Levin's "Demystifying the DMG File Format" and the
old-file-viewer notes on Apple disk images, including the ADC command table),
the EZB Systems ISZ File Format Specification 1.00, redumper's README, MMC-6 and
ECMA-130. Decompressors are pure-Rust dependencies (miniz_oxide, libbz2-rs-sys,
lzfse_rust, lzma-rs).

Cross-checks, run as black boxes (`crates/formats/src/oracle_tests.rs`, skipped
when a tool is missing):

- `qemu-img` writes VHD (fixed, dynamic) and VHDX (fixed, dynamic, 1 MiB and
  32 MiB blocks) files from a known image; our decoding equals both the source
  and qemu-img's own reading, byte for byte.
- 7-Zip extracts our DMG files with every chunk type (ADC with both copy forms),
  a differencing VHD and a differencing VHDX (partially present block, sector
  bitmap); the bytes equal ours.
- CDEmu/libMirage, through its own virtual drive, serves the same 2048-byte
  sectors as our reader for DMG files of a real ISO 9660 image with stored,
  zlib, bzip2 and ADC chunks. (libMirage does not read LZFSE chunks, and refused
  our LZMA one; 7-Zip agrees with us on both.)
- The same libMirage refuses, or aborts on, ISZ files built literally from the
  published specification. Real UltraISO files therefore most likely encode
  the header or chunk table in a way the specification does not describe. Our
  reader checks that the chunk lengths add up to the file size and refuses
  anything else as "not laid out as the published ISZ specification 1.00
  describes", so such a file is reported, never decoded wrongly. ISZ support
  is unconfirmed against real files.

Not cross-checked against real files: UltraISO ISZ (no ISZ writer runs on
Linux), DMG files made by macOS (none at hand; the format checks above use our
own writer, read back by 7-Zip and libMirage).

## AaruFormat (formats-c)

AaruFormat is the native image format of the Aaru data preservation suite. It
is recognised by its magic (`AARUFRMT`) and decoded on the fly like the other
containers, read-only:

- **CDs** (a track table with CD track types) become raw 2352-byte sectors from
  LBA 0 with the image's tracks, so `inspect` shows the real layout and
  `convert` writes BIN/CUE (or CCD, CHD, MDS, ISO). Aaru stores the 2048-byte
  user data of a data sector apart from its sync/header (prefix) and EDC/ECC
  (suffix); where the image marks those as regenerable they are rebuilt, where
  it stores them they are taken from the image. Audio sectors are stored whole.
- **Other media** (DVD, BD, disks) become their user data as stored (2048 or
  512 bytes per sector); `convert --to raw` writes it.
- Sectors the image marks as not dumped read as zeros and are counted in the
  container section; errored, unrecorded and encrypted sectors are counted too.
  Sectors before LBA 0 and after the user area (lead-in, lead-out), subchannel,
  media and sector tags are not exported (a note says so).
- `inspect --verify` decodes every data block and checks the CRC64 of the
  index and of every block, then decodes every sector. Reading a block that
  fails its CRC64 is an error, never silently used.

Read from the specification only (the `docs/spec` AsciiDoc of libaaruformat,
fetched alone; no code of libaaruformat or Aaru was opened): the header,
indexes 1-3 (with child indexes), data blocks, DDT version 1 and DDT2 (status
nibble, data/alignment/table shifts, two levels), the track table, the
compression appendix (LZMA with a 5-byte properties prefix, FLAC, Zstandard)
and the CRC64 rules (CRC64-ECMA; byte-swapped in version 1). The specification
leaves some facts open; these were observed on files Aaru wrote and are noted
in the module: version 1 DDT tables store a zero CRC64, DDT2 entries are 8
bytes with the status in the top four bits, a track's start includes its
pregap except for track 1 (whose pregap lies before LBA 0), and a version 1
FLAC block may decode to more samples than the block holds (padding).

Not read yet: Mode 2 (CD-ROM XA) tracks whose user data is stored without the
subheader (an error names the sector; never guessed), the prefix/suffix that a
version 1 "corrected" table stores for sectors whose EDC/ECC was wrong (those
bytes read as zeros and a note counts the sectors), more than two DDT levels.

### AaruFormat cross-check (Aaru as a black box, 2026-12-22)

Aaru 5.4.2 (writes version 1) and 6.0.0-beta.4 (writes version 2), release
binaries run with `aaru image convert -p "Aaru Format"` on images we made; our
reader then decoded the `.aif` files (`convert --to cue`, `--to iso`, `--to raw`)
and the bytes were compared with the source. Every result is identical:

| Source (SHA-256) | Aaru 6 (v2) | Aaru 5 (v1) |
|---|---|---|
| `cd1.bin` Mode 1 CUE/BIN, 1,600 sectors (`48a7071faff2ca3f...`) | BIN identical, 1 track | BIN identical (LZMA user data, corrected prefix/suffix tables) |
| `cd2.bin` Mode 1 + audio track (300 random sectors) (`526b0a76046dca83...`) | BIN identical, 2 tracks (audio stored uncompressed) | BIN identical (audio as FLAC) |
| `cd3.cue`: `cd2.bin` with a 150-sector INDEX 00 on track 2 | BIN identical, INDEX 00/01 at 00:21:25/00:23:25 as in the source cue | (not made) |
| ISO 9660, 1,600 sectors (`0c7732bcffba8cc5...`) | ISO identical (Aaru stores it as a Mode 1 CD) | Aaru 5 fails on this input |
| ISO 9660, 97,840 sectors, 200 MB (`36a19b36a952d944...`) | ISO identical (3.5 s) | Aaru 5 fails on this input |
| 4 MiB raw disk image (`9103320b8305138f...`) | raw identical, 512-byte sectors, media type 2 | (not made) |

`disc files` and `disc sessions` list the ISO 9660 file systems inside these
images. The unit tests also build images from the specification (version 1 and
2; none, LZMA and Zstandard compression; one- and two-level DDT2;
not-dumped sectors; CD tracks with pregaps), damaged blocks, unknown feature
bits and thousands of mutated files (no panic). Not confirmed against real
files: two-level DDT2 tables, Zstandard blocks and Mode 2 tracks (Aaru wrote
none of these for our inputs).
