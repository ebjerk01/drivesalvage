<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Error-correction data (`drivesalvage ecc`)

Reed-Solomon error-correction data for any image or file, so that a future
scratch or a dying medium loses nothing. Our own format
([ECC-FORMAT.md](ECC-FORMAT.md)); dvdisaster ecc data (RS01, RS03 ecc files,
RS02 and RS03 augmented images) is read too, and RS02 augmented images can be
written. No command opens a device: everything works on files.

## Commands

```
drivesalvage ecc create  IMAGE [-o FILE.ecc] [--redundancy low|normal|high|N%|N] [--block-size N]
drivesalvage ecc create  IMAGE --method rs02 -o OUT [--redundancy ...]       (dvdisaster RS02 image)
drivesalvage ecc augment IMAGE -o OUT (--medium cd74|cd|dvd|dvd-dl|bd|bd-dl | --capacity SECTORS) [--roots N]
drivesalvage ecc augment IMAGE -o OUT --method rs02 (--medium NAME | --capacity SECTORS) [--roots N]
drivesalvage ecc verify  IMAGE [--ecc FILE] [--map MAPFILE] [--scan]
drivesalvage ecc repair  IMAGE [--ecc FILE] [--map MAPFILE] (-o OUT | --in-place) [--map-out MAPFILE] [--scan]
drivesalvage ecc repair  --project DIR.dsr [--ecc FILE] [--track N] [--scan]   (same as: dsr repair DIR.dsr ...)
drivesalvage ecc info    FILE [--scan]
```

Common options: `--json` (one JSON object on stdout), `--progress
text|jsonl|none`, `--threads N` (default: all cores), `--force` (allow
replacing an existing output). Outputs are written to a temporary file and
moved into place at the end; Ctrl-C leaves no partial output. Exit status: 0
good, repaired or nothing to do; 1 damage remains or an error (message on
stderr); 2 usage error; 128+N after signal N.

### create

Writes `IMAGE.ecc` (or `-o`). Redundancy is the number of parity layers
(roots) `m` out of 255:

| Setting | Roots | Extra space | Repairs a scratch covering up to |
|---|---|---|---|
| `low` | 16 | 6.7 % | 6.3 % of the image |
| `normal` (default) | 32 | 14.3 % | 12.5 % |
| `high` | 64 | 33.5 % | 25.1 % |
| `N%` | roots giving `N%` extra space, rounded | | |
| `N` / `Nr` | `N` roots, 1 to 254 | | |

The block size is 2048 for ISO images and 2352 for raw CD `.bin` images
(sizes that are a multiple of 2352 but not 2048), else 2048; `--block-size`
overrides it (512..65536, multiple of 16). Any file size works; the last block
is padded internally.

### augment (for mastering and burning)

Writes the image followed by its ECC area, using as many roots as fit on the
medium (at least 8, at most 170). The image must be whole 2048-byte sectors
(an ISO); the result never exceeds the capacity. Library API for the master
and burn tools:

```rust
use drivesalvage_ecc::{augment, medium_capacity, plan_augment, AugmentOptions, Control};
let cap = medium_capacity("dvd").unwrap();          // 2048-byte sectors
let params = plan_augment(iso_len, cap, 8, 170)?;     // what would fit (no I/O)
let report = augment(iso, out, &AugmentOptions::new(cap), &Control::default())?;
```

Reading a disc: `ecc verify IMAGE` (no `--ecc`) finds the ECC area through the
ISO volume size or the end of the image; `--scan` searches every sector (a
disc with a damaged start). The area keeps two headers and two checksum
tables, so losing one of each is harmless.

### verify and repair

verify reads every block once (in parallel), checks the CRCs and reports
`good`, `repairable`, `partly-repairable`, `unrepairable`, `unverified` or
`digest-mismatch`, with the damaged ranges. A ddrescue mapfile (`--map`) marks
unread areas as known erasures, as does a short (truncated) image.

repair rebuilds the damaged blocks with erasure decoding (positions known from
the checksums and the mapfile: up to `m` per row, i.e. a contiguous scratch of
up to `m * L` blocks). It writes only blocks whose rebuilt content matches the
stored checksum, verifies the image digest after a complete repair, and lists
what could not be repaired and why (`too-many-erasures`, `inconsistent`,
`checksum-mismatch`, `unconfirmed`). With `--in-place` on an augmented image
the damaged parity, headers and tables are restored too. `--map-out` writes
the input mapfile with the repaired blocks marked finished.

### repair --project (`dsr repair`)

Fills the unrecovered sectors of a `.dsr` recovery project from the ECC data
(sidecar via `--ecc`, else the ECC area inside the resolved image, or
dvdisaster RS02 data). The rebuilt sectors are added as a pass of kind
`ecc-repair` (drive identity `ecc:<file name>`, `ecc:augmented` or
`ecc:dvdisaster-rs02`, method `ecc-rs`), resolved into a new generation, and
marked `"ecc_recovered": true` in the report with an `ecc_recovered` count in
the summary. Running it again reports nothing to do. When no row can be
repaired (more unreadable blocks in each damaged row than the ECC data has
roots), the report says so with the row counts, the exit status is 1 and the
project is not changed.

**Projects of 2048-byte sectors** (DVD, BD, a cooked CD read): the resolved
image is the image the ECC data protects, from LBA 0.

**Raw CD reads** (`optical read --mode raw`, 2352-byte sectors): ECC data made
from an ISO (an augmented ISO burned as a data track, an RS02 image, or a
`ecc create` file of the ISO) protects the 2048-byte blocks of one data track,
while the project holds raw sectors of the whole disc: audio tracks, other
sessions, the gaps between them. So each data track of the project's layout
(the tracks the BIN/CUE export writes; a project without a layout is one data
track) is turned into a 2048-byte view: the user data of each resolved sector
(bytes 16..2064 of a Mode 1 sector, 24..2072 of a Mode 2 Form 1 sector), and a
mapfile in which a block is good only if the resolution counts the sector
recovered and it passes the `cd-edc-ecc` check (EDC, ECC P/Q, header address).
This is the same image as `dsr export --format cue` cut to the track with
unreadable sectors as zeros. The ECC data is looked for in the view of each
data track in turn (`--track N` names one); with `--ecc FILE` and several data
tracks, the track must hold as many blocks as the file protects, or be named.
Each rebuilt block is made into a full raw sector again: sync, header with the
sector's address and mode, user data, EDC and ECC P/Q, then checked with the
same `cd-edc-ecc` check before it is added. A Mode 2 Form 1 sector also needs
its subheader, which the ECC data does not hold: it takes the one its nearest
readable neighbours on both sides agree on, and is left out (`not_reencoded`
in the JSON, a note in the text) when they differ. The view is a temporary
file `.ecc-view-*.iso` in the project directory (about 2048 bytes per sector
of the track), removed afterwards. The JSON result's `project.track` names the
track used (number, session, LBAs, mode, unreadable sectors).

Unreadable sectors inside the ECC area itself are not rebuilt in the project
(only the protected data is); export the track and run `ecc repair IMAGE`
for a complete augmented image.

When no ECC data is found, the message names each track searched (LBAs, mode,
how much of it is unreadable). The quick search looks where the header copies
normally are (after the ISO volume, at the end of the track); if those
sectors are unreadable, `--scan` searches every sector for a surviving copy.

## dvdisaster ecc data

Based only on the public *dvdisaster Reed-Solomon Codec specification v1.01*
(<https://dvdisaster.jcea.es/downloads/codecs.pdf>) and black-box comparison
with dvdisaster 0.79.10 (no dvdisaster code read):

* RS01 ecc files and RS03 ecc files: `ecc verify IMAGE --ecc FILE.ecc`,
  `ecc repair ... --ecc FILE.ecc`, `ecc info FILE.ecc` (detected by the
  `*dvdisaster*` cookie).
* RS02 augmented images (the ISO followed by its ecc data, made with
  `dvdisaster -c -mRS02`): `ecc verify IMAGE`, `ecc repair IMAGE`, `ecc info
  IMAGE`, and `dsr repair DIR.dsr` / `ecc repair --project` without `--ecc`
  when the project's image carries RS02 data. Found automatically when the
  image has no drivesalvage ECC area: at the ISO volume size (and +150), then
  by the power-of-two search of the specification (section 3.5), then with
  `--scan` at every sector.
* RS02 creation: `ecc augment IMAGE -o OUT --method rs02 --medium dvd` uses
  as many roots as fit (8 to 170, the layout of section 3.3.1, the same root
  count dvdisaster picks for the same `-n` size); `--roots N`, or `ecc create
  --method rs02 -o OUT --redundancy ...`, sets them. The image must be whole
  2048-byte sectors without RS02 data. The output is what dvdisaster writes
  except for the header's version fields (we record 0.66, the RS02 format
  level) and the development-release flag.
* RS03 augmented images: `ecc verify IMAGE` when no drivesalvage area exists.
* RS02 data in a raw CD project's data track is found and repaired through
  the track view described under `repair --project`.
* Not supported: RS01/RS03 data in `repair --project`; RS03 recovery when the
  CRC layer itself is lost (those sectors are reported `unverified`;
  dvdisaster uses extra heuristics there).

RS02 repair rebuilds every part of the image: ISO sectors (checked by their
CRC32), CRC sectors, parity and header copies. The damage model:

* an ISO sector is an erasure if its CRC32 differs, the file ends before it,
  or a `--map` mapfile marks it unread; CRC sectors and parity likewise when
  missing or unread, and a CRC sector also when it is all zero or most of its
  checksums disagree with readable sectors (then its ISO sectors are
  *unverified* until the row holding it is repaired, after which they are
  checked again: the bootstrap of section 3.7);
* parity has no per-sector checksum: an all-zero parity sector counts as
  damaged only when the parity MD5 (`eccSum`) fails; parity garbled with
  other bytes is located per row by errors-and-erasures decoding
  (Berlekamp-Massey) and, once the data is whole, by re-encoding the parity
  and rewriting the sectors that differ;
* a row is repaired only when its rebuilt ISO sectors match their CRC32 or
  spare syndromes confirm it, and a complete repair must reproduce the image
  MD5 (`mediumSum`); nothing unconfirmed is written.

Checked on the build host against dvdisaster 0.79.10 (see the cross-check
table below): our verify agrees with dvdisaster on RS01, RS03 file, RS02 and
RS03 augmented images; images repaired by our code from dvdisaster
RS01/RS02/RS03 data are byte-identical to the originals and to dvdisaster's
own repair; RS02 images we create pass `dvdisaster -t` (every MD5 good) and
are repaired by `dvdisaster -f` to the exact original.

### RS02 cross-check (dvdisaster 0.79.10, build host, 2026-12-22)

Three generated ISO images, each augmented by `dvdisaster -c -mRS02 -n SIZE`
and by `drivesalvage ecc augment --method rs02 --capacity SIZE`. Damage: a
zeroed run of `roots * layer size / 2` image sectors, 25 random-garbled image
sectors, a garbled CRC sector, the zeroed first header, 3 garbled parity
sectors and the zeroed first header copy; separately, the last third of the
parity cut off (truncated file). SHA-256 prefixes of the whole augmented image:

| Image | Layout (same from both tools) | dvdisaster's image | ours |
|---|---|---|---|
| 9,136-sector ISO, `-n 300000` | 170 roots, layer 108, 2^p 512 | `0b0201881785f5e7` | `fce184ebac3a3bed` |
| 5,000 random sectors, no PVD, `-n 6000` | 38 roots, layer 24, 2^p 32 | `d55516641979d706` | `f1fa73fd7ad48e0c` |
| 97,840-sector ISO, `-n 125000` | 54 roots, layer 488, 2^p 1024 | `515c86282fada31e` | `5ab3ccb689160e68` |

For every image: the two outputs differ only in the header sectors (version
fields, flag, self-CRC); `dvdisaster -t` on ours reports the data, CRC and ecc
MD5 sums good; our `ecc verify` on dvdisaster's says `good`; the damaged
copy, repaired by `drivesalvage ecc repair` and by `dvdisaster -f`, of each
tool's image is byte-identical to that image (12 repairs, all identical), and
so is our repair of the truncated copies (6 more). On the image without a
volume descriptor, the header was found by the power-of-two search (a copy at
sector 5,120).

## Performance

Measured on the build host (Intel i7-8086K, 6 cores / 12 threads, AVX2), a
2 GB file in the page cache, release build:

| Operation | Time | Throughput |
|---|---|---|
| create, normal (32 roots), 12 threads | 4.28 s | 468 MB/s (encoding alone 803 MB/s) |
| create, normal, 6 threads | | 390 MB/s |
| create, high (64 roots) | | 234 MB/s |
| create, scalar code (`DRIVESALVAGE_ECC_SCALAR=1`) | | 109 MB/s |
| dvdisaster RS03, 32 roots, same file (reference) | 4.02 s | 476 MiB/s |
| verify | 2.10 s | 950 MB/s |
| repair 100,000 zeroed blocks (200 MB) | 18.3 s | |

The GF(2^8) multiply-add uses AVX2 (split-nibble table lookup) when the CPU
has it, else a table-driven scalar loop.

## Limitations

* A sidecar ECC file protects the image, not itself: a damaged sidecar still
  works as long as one header copy, one table copy per table block and enough
  parity survive (damaged parity blocks count as erasures), but it is not
  repaired. Keep it on other media.
* Damage whose position is unknown (a block that reads without error, matches
  no checksum and is not in the mapfile) is still located through the per-block
  checksums; only a block whose checksum entry is lost in both table copies
  can go unnoticed, and is then confirmed by the spare syndromes.
* Tested on generated images and files, not yet on burned discs.
