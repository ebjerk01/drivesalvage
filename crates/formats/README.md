<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-formats

Optical disc image formats for drivesalvage (M11, priority 0/1): one disc layout
model, readers and writers for CUE/BIN, ISO and CloneCD (CCD/IMG/SUB), and
conversion between them that **reports every lossy step**. Native Rust, std plus
`serde` (for the JSON reports); no external tools.

CLI: `drivesalvage inspect <image> [--verify] [--json]` and
`drivesalvage convert <in> <out> [--to cue|iso|ccd] [--repair] [--multi-bin]
[--force] [--json]`.

## The model

`DiscLayout`: sessions (disc type from the TOC A0 entry, lead-out), tracks
(number, mode: audio / Mode 1 / Mode 2, storage format, flags DCP/4CH/PRE/SCMS,
ISRC, CD-TEXT strings, indexes 00..99, stored or unstored pregap/postgap), the
files, and **extents** that map every LBA of every track to bytes of a file (or to
an unstored gap). `SectorSource` reads one sector by absolute LBA and says what is
stored: the raw 2352 bytes, 2048 bytes of user data, a 2336-byte Mode 2 body,
nothing (unstored gap), or missing (file too short); plus de-interleaved P-W
subchannel when the image has it.

Mode 2 tracks are one mode: each sector's subheader says Form 1 or Form 2 (or the
sector is formless). `inspect --verify` counts the forms found.

## Formats

| Format | Reads | Writes | Stores | Does not store |
|---|---|---|---|---|
| CUE/BIN | yes | yes | track types AUDIO, CDG, MODE1/2048, MODE1/2352, MODE2/2336, MODE2/2352, CDI/2336, CDI/2352; INDEX, PREGAP, POSTGAP, FLAGS, ISRC, CATALOG, TITLE/PERFORMER/SONGWRITER, REM, `REM SESSION nn`; single- and multi-file; FILE BINARY, MOTOROLA (audio byte-swapped), WAVE (CD-audio PCM) | subchannel (except CD+G), the raw TOC, CD-TEXT packs; AIFF/MP3 files are refused |
| ISO | yes | yes | 2048-byte user data of one data track | everything else: other tracks, pregaps, sync/header/EDC/ECC, subchannel, TOC |
| CloneCD | yes | yes | `.ccd` (raw TOC entries incl. A0/A1/A2/B0/C0, sessions, MODE, INDEX, ISRC, CATALOG, CD-TEXT packs), `.img` (2352 bytes per sector, LBA n at sector n), `.sub` (96 bytes de-interleaved P-W per sector) | cue-style CD-TEXT strings, SCMS; scrambled data tracks (`DataTracksScrambled=1`) are refused |
| bare `.bin`/`.img` | yes | via CUE | one track, type inferred from the first sector | |

Parsers report errors with line numbers and never panic on garbage (fuzz tests).
Cue sheets: case-insensitive keywords, BOM, CRLF, tabs, quoted names, backslash
paths, case-insensitive file name fallback. Written cue sheets use CRLF; CCD files
use CRLF as CloneCD does.

## Conversion

| from \ to | CUE/BIN | ISO | CCD/IMG/SUB |
|---|---|---|---|
| CUE/BIN | copy: lossless; `--multi-bin` re-splits | first data track's user data (checked) | raw sectors; cooked sectors get generated sync/header/EDC/ECC; unstored gaps written as generated sectors; Q/P subchannel generated; TOC synthesized |
| ISO | Mode 1/2352, raw fields generated | copy | as from CUE |
| CCD | main channel lossless; .sub and non-standard TOC entries dropped | as from CUE | copy: lossless (raw TOC kept) |

Every step that drops, generates or changes data is a `Loss` in the report, with a
kind and a detail: `subchannel_dropped`, `subchannel_generated`,
`raw_fields_generated`, `raw_fields_dropped`, `track_dropped`, `pregap_dropped`,
`gaps_generated`, `zero_filled`, `outside_tracks_dropped`, `toc_synthesized`,
`toc_entries_dropped`, `session_layout_changed`, `metadata_dropped`,
`missing_sectors`, `damaged_sectors`, `sectors_repaired`. A report with none is
`lossless`.

- **Damage is never converted silently.** ISO output analyses every raw sector
  (EDC/ECC, `drivesalvage-cdsector`); failing sectors are copied as they are and
  listed; `--repair` repairs what the ECC can, accepted only when the EDC then
  matches, and lists those too. Raw copies keep the input bytes unchanged unless
  `--repair` is given.
- Mode 2 Form 2 or formless sectors cannot go into an ISO: the conversion stops.
- Generated subchannel is P (set in index 00) and mode 1 Q positions only (no
  catalog/ISRC frames), and is always reported as generated.
- Files are never written in place: outputs go to temporary files and are renamed
  at the end; an output may never be an input (path, `..`, symlink or hard link),
  and an existing output is replaced only with `--force`.

## Limits

- Multi-session cue sheets: `REM SESSION nn` starts a session, and the standard
  gap (11 400 sectors before session 2, 6 900 before later ones) is assumed. A
  CloneCD image whose sessions are placed differently is reported
  (`session_layout_changed`) when written as a cue sheet.
- CloneCD: the IMG is taken to map LBA n to sector n; areas outside every track
  are reported, not kept. Synthesized TOCs carry zero lead-in times and no B0/C0
  entries. The CloneCD format is described from public community documentation
  and has not been checked against CloneCD itself.
- A cue sheet PREGAP adds unstored sectors to the disc addresses (the CDRWIN
  meaning; `cdrdao show-toc` reads our sheets the same way). libcdio 2.2.0's image
  driver (`cd-info`) does not: it addresses only the stored sectors, so later
  tracks appear earlier there.
- Pregap Q relative time is generated counting down to zero at the end of the
  pause (ECMA-130 22.3.3); an image read from a disc keeps whatever the disc had.
- CD+G (`CDG`) subcode is kept as raw R-W; P and Q of CD+G tracks are generated
  when written to CloneCD.
- No MDS/MDF, NRG, CHD, CDI, redumper or AaruFormat yet (M11 later priorities).

## Relation to the native recovery format (`.dsr`)

These formats hold one resolved copy of each sector. The planned `.dsr` format
(M11, not in this crate yet; the `merge` crate's sample store is its prototype)
keeps the evidence they cannot: every distinct read, C2 masks, sense data, the
drive and read offset, confidence and provenance per byte. CUE/ISO/CCD stay the
exchange formats, and an export from `.dsr` to them will go through this crate's
lossy-step reporting.

## Provenance

Written from public documentation only (each module cites its sources): the CDRWIN
cue sheet format (CDRWIN and cdrdao user documentation, Hydrogenaudio wiki),
ECMA-130 (sector layouts, subcode Q), the Red Book Q CRC as given in ECMA-130 and
the CRC RevEng catalogue (CRC-16/GSM check value), MMC-6 (READ TOC format 0010b,
READ CD sub-channel layouts), community descriptions of the CloneCD file set, and
the RIFF/WAVE description in the Microsoft Multimedia Programmer's Reference. No
code of libmirage, cdrdao, bchunk, ccd2iso, Aaru, redumper or other image tools
was read or copied. Tests build every image in code; the optional `#[ignore]`d
interop tests run installed tools (libcdio `cd-info`, `isoinfo`, `cdrdao`)
against images written by this crate.
