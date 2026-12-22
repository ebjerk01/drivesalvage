<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Hashes and redump-style verification

`hash` computes, for each track of an image, the size, CRC32, MD5 and SHA-1 that
disc preservation databases (redump.org and its DAT files) record. `verify`
checks an image against such a DAT file.

## What is hashed

A track's bytes are its **stored** sectors from its first sector (index 00, the
pregap, where the image stores it) to the sector before the next track's first
sector, in the image's storage form:

- raw images (BIN/CUE, CCD/IMG, raw BIN): 2352 bytes per sector;
- ISO images and `MODE1/2048` tracks: 2048 bytes per sector;
- `MODE2/2336` tracks: 2336 bytes per sector (databases hash 2352-byte sectors,
  so these will not match them; a note says so).

For a BIN/CUE image laid out the redump.org way (one BIN per track, each
starting at its pregap) the track hashes are exactly the BIN files' hashes. A
single-BIN image gets the same per-track hashes, so it can be checked against a
DAT without splitting it. For an ISO (DVD, BD) it is the whole file. Unstored
gaps (cue `PREGAP`/`POSTGAP`) are not part of any file and are not hashed.
Containers (DMG, VHD, VHDX, ISZ) are hashed as the image they hold.

The cue sheet itself is hashed as it is on disk. Its text differs between tools
even when the layout is the same, so `verify` reports it but does not decide on
it.

## Commands

```
drivesalvage hash disc.cue
drivesalvage hash disc.cue --name "Game (Europe)" --dat-out disc.dat
drivesalvage verify disc.cue --dat "Sony - PlayStation - Datfile (2026-12-01).dat"
```

- `--name NAME` names the files in the output and the DAT (default: the image's
  file name without extension). Files are named the redump.org way:
  `NAME (Track N).bin` (two digits from ten tracks on), `NAME.bin` or `NAME.iso`
  for a single track, `NAME.cue`.
- `--dat-out FILE` writes a one-game DAT in the Logiqx XML form (the form
  redump.org and clrmamepro use). It is a new file; `--force` replaces one.
- `--json` prints the report as JSON; `--progress text|jsonl|none` reports
  progress (JSON Lines on stdout, then the result as one line). Ctrl-C stops.

`hash` exits 1 when sectors are missing from the image (its hashes are then not
those of a complete dump).

## Matching

`verify` reads the DAT (Logiqx XML, or the older clrmamepro text form), hashes
the image, and for each track looks for files of the DAT with the same size and
hashes: every hash both sides have must agree, and at least one must be
compared. The game that most tracks match is chosen. The image is **verified**
(exit status 0) when every track matches a file of that game and the game has no
other data file. Otherwise, for each track:

- `match`: it matches a file of the game;
- `matches another game`: it matches files of other games only;
- `NO MATCH`: no file of the DAT has its size and hashes; the game's file
  expected at that position is shown with its size and hashes, so a damaged or
  differently cut track is easy to spot.

DAT files are not shipped with drivesalvage; use the ones you downloaded.
Nothing is sent over the network.

## Typical uses

- After a rescue: `convert` the result to BIN/CUE (`--multi-bin` for one BIN per
  track), then `verify` it against the database.
- After `redumper import`: `verify out/game.cue --dat ...`.
- To compare two dumps of the same disc: `hash` both and compare the lines, or
  `hash --dat-out` one and `verify` the other against it.
