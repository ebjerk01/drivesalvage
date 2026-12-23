<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Disc quality scans

```
drivesalvage quality /dev/sr0 [--graph scan.svg] [--zones 50] [--json]
```

A quality scan reads the whole disc once, zone by zone, and tells you how
hard the drive had to work. It sends only read commands that are on the MMC
allow-list ([SAFETY.md](SAFETY.md)), changes no drive setting, and writes
nothing to the disc.

## What it measures

| Disc | Method | Per zone |
|---|---|---|
| CD, drive reports C2 error pointers | READ CD with C2 error bits (MMC-6 6.19, Table 355) | sectors with C2 errors, C2-flagged bytes, failed reads, sectors read only on a retry, unreadable sectors, read speed |
| DVD, BD, CDs without C2 pointers | read speed and retries: READ (10) (DVD/BD) or raw READ CD (CD) | failed reads, sectors read only on a retry, unreadable sectors, read speed |

- **C2 errors** are bytes the drive's second error-correction stage could not
  correct. The drive then tries again or hides the error (audio
  interpolation); a data sector may still be rebuilt by its own ECC.
- **C1 errors, DVD PI/PO and BD LDC/BIS** are only reported through
  vendor-specific commands. drivesalvage does not send them, so these counts
  are not shown. The read-speed scan is the public substitute: a drive slows
  down and retries where the disc is hard to read.
- A chunk that fails is read again one sector at a time, each sector with
  `--retries N` more attempts (default 2). *Failed reads* counts every failed
  command; *read on a retry* counts sectors that needed more than one
  attempt; *unreadable* sectors never read.
- **Bad areas are skipped**, as in `optical read`: after 4 unreadable
  sectors in a row, or `--area-time S` seconds (default 60; 0 = no limit)
  in one bad area (from its first failed chunk to the next chunk that reads
  cleanly), the rest of the chunk is left unread, and each further failed
  chunk of the area is jumped over with a jump that doubles (one chunk up to
  1/128 of the scan). Those sectors are reported as *not scanned*
  (`unscanned_sectors`), apart from *unreadable*: the scan did not try them.
  The verdict of such a disc is "damaged" in any case. `--no-skip` reads
  every sector of every bad area, which on a damaged disc can take hours.
- **Slow zones** (speed scan) are zones read at less than half the median
  speed of the three zones on either side. Drives read the outside of a disc
  faster than the inside (CAV), so zones are compared with their neighbours,
  not with the whole disc; the first zone (spin-up) is never judged.
- Sectors a drive refuses as the wrong kind (ILLEGAL REQUEST) are counted
  apart and are not damage. On a CD only the tracks are scanned, so the gaps
  between sessions are left out.

## The verdict

| Level | When |
|---|---|
| good | no C2 errors, no failed reads, no slow zones |
| fair | a few C2 errors (under 1% of sectors), reads that failed once and then worked, or slow zones |
| poor | 1% or more sectors with C2 errors, or sectors that needed retries |
| damaged | sectors that could not be read at all |

Exit status: 0 for good and fair, 1 for poor and damaged, 130 when stopped
with Ctrl-C (the counts then cover what was scanned).

Drives count differently. Compare scans made with the same drive (and
preferably the same speed) to see whether a disc gets worse. A good scan
with one drive does not promise that every drive reads the disc.

## The graph

`--graph OUT.svg` writes two panels over the disc position (LBA): read
speed on top and errors per zone below (C2 sectors, or failed reads and
retries, with unreadable sectors stacked in red). Slow zones are shaded.
Sectors that were **not scanned** (bad areas jumped over, or the rest of the
disc after a stop) are a grey hatched band in both panels, with a "Not
scanned" legend entry, so they read neither as "no errors" nor as damage; a
zone's band is as wide as its unscanned share. The x axis counts sectors
from 0 in round steps (1, 2 or 5 × 10ⁿ, labelled like `50k` or `1.5M`) and
ends with the exact last sector at the right edge. The file is new; an existing
file is never overwritten. The JSON report (`--json`) has the same zone table
(`planned_sectors` per zone; planned minus `sectors` were not scanned).

## Tested

Against the virtual drives: an audio CD with C2-flagged, retried and
unreadable sectors, and a DVD with an unreadable and a slow region
(`crates/cli/src/quality/tests.rs`). **Not yet run on a real drive**; the
hardware test kit ([HWTEST.md](HWTEST.md)) includes a quality scan of the
scratched test disc.
