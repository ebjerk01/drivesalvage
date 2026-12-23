<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Recovery engine

How `optical read`, `optical recover`, `dsr merge`/`dsr export` and
`image --command-timeout` recover a medium. Live progress: docs/PROGRESS.md.
OmniDrive raw reads: docs/OMNIDRIVE.md. What may be sent: docs/SAFETY.md.

## Wrong-mode sectors are not damage

A cooked read (READ (10)/(12), 2048 bytes) of a sector that is not Mode 1 /
Mode 2 Form 1 (audio, Mode 2 Form 2, formless Mode 2) is refused at once with
ILLEGAL REQUEST, ILLEGAL MODE FOR THIS TRACK (05/64/00, MMC-6 Annex F). So is
the gap between two sessions. Such a refusal is never retried and never
counted as damage:

- On a CD whose drive reads raw, the sector is re-read with READ CD (any
  type, 2352 bytes) and classified from the sector itself (ECMA-130: sync,
  header MSF, EDC): a verified Mode 1 / Form 1 sector is user data; Form 2,
  formless and audio sectors are kept raw as **wrong mode** (`M` on the map).
  After a chunk with wrong-mode sectors the next chunks are read raw directly
  until one holds none.
- A run of refused chunks (the session gap) costs one or two commands per
  chunk: only the last sector of a refused chunk is tried alone.
- `--no-raw-fallback` turns the re-read off; refused sectors are recorded as
  wrong mode (report: `wrong_mode_ranges`).

## Bad areas: skip first, fill later (default)

A sector the drive cannot correct costs it seconds of its own retries before
it reports the error: about 20 s per L-EC-uncorrectable sector on an ASUS
BW-16D1HT. A sanded or scratched band (a short bad run on every revolution,
over thousands of revolutions) read sector by sector would keep the first
pass there for many hours before the rest of the disc was read once. So
`optical read` and `optical recover` work like GNU ddrescue:

1. **Sweep** (the first pass of a run): chunks are read in order; a chunk that
   fails is not split but left untried. The next reads are half the size,
   down to 4 sectors, so periodic damage (a sanded ring: a couple of bad
   sectors every 20) is read between the bad sectors instead of skipped
   whole; reads double again after two chunks' worth of good sectors
   (`smaller_reads` per pass counts the reads below the chunk size). Only
   after three failures in a row at the smallest size does the read jump
   ahead. The jump starts at the chunk size, doubles after each further
   failure (up to `--skip-max`, by default 1/128 of the range, at most 65536
   sectors) and halves after each read that works, so a solid bad area still
   costs only a few reads. The report and the map show the jumped-over
   sectors as untried (`skipped_sectors` per pass).
2. **Fill** (the next passes; in the same pass when the run has only one):
   every untried gap is read inwards from both edges, from the left forwards
   and from the right backwards. Reads double after a success (up to the
   chunk size) and drop to single sectors after a failure; a bad sector is
   recorded, and after 3 bad single sectors in a row the fill goes on from
   the other edge (an edge with spread damage keeps reading the good sectors
   between the bad ones instead of turning at each one). Good sectors next
   to good data come first, and each bad sector is met once.
3. **Retries**: only then are failed sectors read again (the retry part of
   each pass, as before).

`--gap-time S` caps the time per gap per pass: the rest of a gap stays
untried for the next pass, so one bad area cannot use up a pass that other
gaps need (`deferred_sectors`). `--no-skip` restores the old behaviour: a
failed chunk is read one sector at a time at once.

Failed reads that take over 5 s are counted (`slow_failures`,
`slowest_failure_ms`). They are the drive's internal retries; with
`--allow-drive-state --drive-retries 1` (or 0) a bad sector fails fast, and
the text summary suggests it. Fewer drive retries can also mean fewer
recovered sectors: use them for the first passes over a damaged area, and
let the last pass run at the drive's default. `--sweep-drive-retries N` does
that within each run: the sweep and fill reads use N, the retry reads use
`--drive-retries` or the drive's own count (the count is switched with the
same MODE SELECT before each part and restored at the end). On a sanded CD
in the real test (docs/HWTEST.md) 40 sectors of fill took 65 s at the
drive's default and 5.2 s with 0.

## Audio sectors: agreeing reads (`--agree N`)

Audio sectors have no EDC, so no read of one can be verified. Without a rule
every audio sector would stay a best guess and be re-read on every pass. An
audio (uncheckable) sector is **agreed**, and counts as recovered, when at
least N reads without C2 errors returned identical bytes and no other read
without C2 errors differs: the "test and copy" rule of secure audio rippers.
Reads flagged by C2 count neither for nor against. The default is N = 2
(`optical read`, `optical recover`, `optical merge`, `dsr merge`); `--agree 0`
turns it off, a larger N asks for more agreeing reads. Agreed sectors are not
re-read by later passes; the merge summary counts them as `agreed`.

A drive that caches audio, or that lies about C2, can return the same wrong
bytes twice; for archival rips use `audio rip` (secure mode, AccurateRip) as
well, or raise N and read with another drive.

## Retry strategy (opt-in)

| option | effect |
|---|---|
| `--fua-retries` | retry reads with READ (12) FUA=1 (OmniDrive: its FUA bit) so the drive reads the medium, not its cache. ROM or finalized discs only; refused for raw READ CD (no FUA bit). |
| `--vary-retries` | retry pass *k* reads each bad LBA inside a window of 1, 2, 4, 8, 16 sectors, from below on even passes and from above on odd ones |
| `--retry-budget N` | at most N retry reads per bad range per run; the rest is listed as `budget_exhausted` for another drive or run |

## Several drives: `optical recover`

```
drivesalvage optical recover --project disc.dsr --drive /dev/sr0 --drive /dev/sr1 [--passes 3]
```

1. The first drive reads the whole disc once (one pass: forward reads only).
2. The project is merged; the still-unrecovered ranges are listed.
3. Each following drive reads only those ranges (`--passes` retry passes,
   the read options given), and the project is merged again.

Every sample is recorded with its drive's id (vendor, product, serial) in the
project's log. The merge votes per sector across all drives with **balanced
sources**: each drive (and speed and method) gets one equal share of the vote,
so a drive that returned the same wrong bytes many times cannot outvote the
others. The report lists for each drive its samples, failed reads, the
sectors its data contributed to, and the sectors only it recovered
(`sole_sectors`). `dsr merge` reports the same per-drive table.

## Exports

`dsr export P.dsr --format image|user-data|cue|ccd`:

- `cue`: BIN/CUE of the raw (2352-byte) sectors, one BIN. A multi-session
  layout gets `REM SESSION nn` lines; the gap between sessions is not stored
  (a cue sheet implies the standard gap: 11 400 sectors before session 2,
  6 900 later) and is refused if the disc's gap differs (use `ccd`). The
  mapfile counts BIN sectors. Projects recorded before session lead-outs were
  kept (session 1's last track running on to session 2) are ended at the
  lead-out from the raw TOC, or else at the standard gap.
- `ccd`: CloneCD (`.ccd` + `.img`, `.img.map`), every LBA from 0 to the end
  of the last track including gaps; the full TOC from the drive's raw TOC
  (READ TOC format 2) when the project recorded it, otherwise synthesised.
  Needs the merge to cover LBA 0..end.
- `user-data`: 2048-byte user data; a DVD raw project (2064-byte sectors) is
  cut to bytes 12..2060.
- Audio CDs: `optical read --project` keeps the media catalog number, each
  audio track's ISRC (READ SUB-CHANNEL) and the raw CD-TEXT packs (READ TOC
  format 0101b) in the layout, once per project (unassigned, all-zero codes
  are left out). `cue` writes CATALOG, ISRC and the CD-TEXT TITLE, PERFORMER
  and SONGWRITER of the disc and of each track; `ccd` writes CATALOG, ISRC
  and every CD-TEXT pack. Projects read before this get the codes on their
  next `optical read`.
- A folder in `-o` that does not exist yet is created.

`vdrive mount P.dsr` serves a raw CD project through its BIN/CUE export, so
multi-session projects mount with all sessions.

## Disks: `image --command-timeout MS`

The native engine normally reads a disk with `pread` under the kernel's
timeouts (30 s per command, then several retries and resets). With
`--command-timeout MS` (100..600 000) it reads an sd block device with SCSI
READ (16) through SG_IO, each command aborted after MS milliseconds:

- a timed-out command is a timeout for the rescue engine (skipped, retried in
  later phases, counted in the notes);
- a UNIT ATTENTION after a reset is retried once (not a medium change or
  medium removal);
- a medium error or other sense marks the block bad; ILLEGAL REQUEST stops the
  run; a gone device goes to `--wait-reconnect` handling.

The kernel's error handling still runs after a timeout. Tested against
`scsi_debug` (DSTEST vendor): injected medium errors are mapped exactly,
injected timeouts are reported and the image completes.
