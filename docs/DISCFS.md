<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Disc file systems and file recovery (`disc`)

`drivesalvage disc` reads the file systems of an optical disc image and says,
file by file, what was rescued. It never writes to the image, its mapfile or
the layout file, and never overwrites output without `--force`.

| Command | What it does |
|---|---|
| `disc files IMAGE` | List every file: intact, damaged (exact byte ranges and disc sectors) or unknown (metadata lost). |
| `disc extract IMAGE -o DIR` | Copy intact files (with `--include-damaged` also damaged ones, holes zero-filled, plus a `.damage.json` sidecar). |
| `disc sessions IMAGE [-o DIR]` | List each session of a multi-session disc and the files only older sessions hold; `-o` copies those to `DIR/session-N/`. |
| `disc salvage IMAGE --map MAP -o DIR` | Partial previews and copies of damaged photos and media; see [SALVAGE.md](SALVAGE.md). |

Every command has `--json`. Exit codes: 0 success, 1 failure (no readable file
system, a file could not be written), 2 usage error.

## Inputs

- **An image of 2048-byte sectors** (`.iso`, a DVD/BD image, the data view of
  a CD) with its GNU ddrescue mapfile (`--map`). `--offset BYTES` when sector 0
  is not at the start of the file.
- **A disc image format**: cue sheet (`.cue`), CloneCD (`.ccd` / `.img`),
  CHD, Alcohol MDS/MDF, Nero NRG or DiscJuggler CDI. Their unreadable areas
  come from the image itself (audio tracks, gaps, sectors no file stores), so
  `--map` and `--offset` are refused. Raw sectors are read through each
  format's sector source, so CD-ROM XA Form 2 files work on all of them; an
  image storing only 2048-byte sectors (a DVD CHD) is read as user data.
- **A bare raw image of 2352-byte sectors** (`.bin` / `.img`, detected from
  its contents, or forced with `--raw`; `--first-lba N` when its first sector
  is not LBA 0, as in the raw `.img` the app saves for a multi-session CD).
  The mapfile then describes the raw file; `--layout` gives its cue / CCD
  session layout. The file systems are read through the 2048-byte user
  data of Mode 1 and Mode 2 Form 1 sectors; audio, Form 2 and unread sectors
  count as unreadable in that view.
- **A DMG, VHD, VHDX or ISZ container** of either of the above is read through
  its decoder (see `docs/FORMATS.md`); a raw stream inside is detected the
  same way as a bare `.bin`.

## File systems

- ISO 9660 with Joliet and Rock Ridge, UDF 1.02-2.60, bridge discs (UDF and
  ISO 9660 are cross-checked file by file).
- **HFS and HFS+ / HFSX**: whole-volume images, volumes inside an Apple
  partition map (512- or 2048-byte map blocks), HFS+ inside an HFS wrapper,
  and the HFS side of **hybrid ISO/HFS discs**. On a hybrid disc the ISO 9660
  view is listed by default and an info line gives the HFS file count; use
  `--view hfs` to list and extract the Mac side. HFS+ names are shown in
  composed Unicode (NFC); `/` in a Mac name becomes `:`. A file's **resource
  fork** is extracted as an AppleDouble file `._name` next to it (AppleDouble
  v2 header with the Finder info, then the fork), which macOS and most archive
  tools understand. Symlinks and hard links are resolved; the HFS+ private
  folders and journal files are hidden (`hfs.hidden` in the JSON). When the
  volume header is unreadable the alternate copy at the end of the volume is
  used.
- `--view auto|udf|iso|hfs` picks the listing (auto: UDF, then ISO 9660, then
  HFS).

## CD-ROM XA Form 2 files (Video CD, Picture CD, CD-i)

Files stored in Mode 2 Form 2 sectors carry 2324 user bytes per sector, which a
2048-byte image cannot hold. Given a raw image, `disc files` re-assesses every
file that lies in Form 2 sectors from the raw sectors: its size becomes the XA
size (2324 bytes per Form 2 sector, 2048 per Form 1 sector), it is listed as
`intact/XA` when the raw image holds all its sectors, and `disc extract` writes
it as Video CD tools do (the user data of each sector, in order). A Form 2
sector that was not rescued is a zero-filled hole at its XA offset. The JSON
entry has `"xa": {form2_sectors, form1_sectors, unread_sectors,
recorded_size}`.

## Sessions

A CD written in several sessions has a volume descriptor set in each session
(16 sectors after the session's first track). Directory and file locations are
absolute, so an older session's tree still reads files that a later session
replaced or dropped.

- The session layout comes from the image itself (cue, CCD), from `--layout`
  (a cue sheet, CCD file or `.dsr` project), or from a scan for volume
  descriptor sets. The scan accepts a set at sector S only when its root
  directory lies at or after it, inside the session, and starts with a record
  pointing back at itself; that rejects ISO images stored as files on the disc.
  Both conventions for the volume space size are accepted (the whole disc, as
  ECMA-119 says, or the session alone, as xorriso writes it).
- `disc files` / `extract` list the **last** session by default (the disc as
  the writer left it); `--session N` picks another, `--session-start LBA`
  gives the start directly.
- The volume recognition sequence is read from sector 16 of the listed
  session (ISO 9660 and UDF both record it in the last session). Sectors a
  raw image shows to be audio are not searched for descriptors, so an
  Enhanced CD's audio session reports no unreadable descriptors.
- `disc sessions` lists every session and the files only older sessions hold:
  `deleted` (the last session does not list the path) or `replaced` (the last
  session lists other data under the same path). Each version is listed once,
  under the newest session that has it. `-o DIR` copies them to
  `DIR/session-N/<path>`.

An image written to overwriteable media (`xorriso -dev` on a file, DVD+RW,
BD-RE) has no separate sessions: the new descriptor set replaces the old one.
The older trees are still on the disc; `--scan always` finds them (below).

## Damaged metadata: rebuilding by scanning

When the volume descriptors, the root directory, a directory, the UDF anchor
or volume descriptor sequence, the file set descriptor or the HFS catalog
header cannot be read, the readable tree is incomplete. `--scan auto` (the
default) then examines every rescued sector:

- **ISO 9660**: a directory starts with its own record (identifier 00h) and its
  parent's (01h); the root is its own parent. Every directory found is read,
  with Rock Ridge names where present; Joliet directories (names in UCS-2) form
  a second tree, and the flavour the listing uses is preferred.
- **UDF**: (extended) file entries with a valid tag checksum and CRC. Their tag
  location is their own block number, so the sector minus that number gives the
  partition start; the start most entries agree on (at least 75%) is used and
  the directories are walked with the normal reader. Only physical partitions
  are rebuilt this way: on VAT (UDF 2.01 CD-R) and metadata-partition (UDF
  2.50+) discs the tag locations are not physical and the scan is not used.
- **HFS / HFS+**: the catalog file (or, without a volume header, the whole
  partition) is scanned for B-tree leaf nodes; files are put together by parent
  ID.

The tree reached from a root is merged into the listing: files the listing
does not already have (by path and by data location) are added with the
directories leading to them. Directories no root reaches go to
`/lost+found/dir-<sector>` (or `/lost+found/tree-<sector>` for an older root
and `/lost+found/#<CNID>` on HFS), with their own names kept. Everything found
this way is marked **RECON** in the listing and `"reconstructed": true` in the
JSON: names, places and sizes come from structures that no longer hang
together, so check them. The JSON `scan` object says why the scan ran and what
it found. `--scan always` runs it on intact discs too (to find older,
overwritten trees); `--scan never` turns it off.

## For the app (library API)

The CLI crate exposes everything the app needs in-process:

- `drivesalvage::disc::run(args)` (also routed through `api::run`) for `files`,
  `extract`, `sessions` and `salvage`, with the same arguments and JSON.
- `drivesalvage::disc::load(&DiscArgs) -> Loaded` (the opened source, the
  `DiscReport` with XA files resolved, the chosen session) and
  `drivesalvage::discsessions::sessions(&DiscArgs)`.
- `drivesalvage::discsrc::open(&SourceArgs, cancel)` opens any input, with a
  cancel / progress callback for the one pass that classifies a raw image.
- In `drivesalvage-discfs`: `xa::{UserView, RawFile, RawSource, resolve_xa,
  write_xa_file}`, `session::{scan, analyze_sessions}`, `scan::scan`, and
  `extract::{extract_with, extract_entries}` (with a writer hook for XA
  files).

## Testing

Unit and integration tests build their images at test time (no image files in
the repository): synthetic ISO 9660 / UDF / HFS / HFS+ volumes with damage
from generated mapfiles, two-session images, raw XA BIN/CUE images, and
hostile inputs (bit flips, truncation, planted fake directory records). Oracle
tests (ignored by default, `cargo test -p drivesalvage-discfs -- --ignored`)
use xorriso (`-as mkisofs -C/-M` second sessions, `-dev` grown images,
`-hfsplus` hybrids), genisoimage (`-hfs`), hfsutils and mkfs.hfsplus.
