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
