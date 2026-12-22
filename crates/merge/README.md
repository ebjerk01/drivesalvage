<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-merge

Multi-pass merge engine for optical disc recovery. Damaged discs often return
*different* wrong bytes on each read, and CD drives report which bytes they could
not correct (C2 error pointers). Combining many reads of each sector — different
passes, speeds, even different drives — recovers sectors that no single read
gets. This crate does the combining. It never talks to a device.

## Model

- A **`ReadSample`** is one read attempt of one LBA: pass number, source (drive
  id, speed, read method) and outcome — `Data { bytes, c2 }` (C2: one bit per
  byte, MSB first, as in MMC READ CD) or `Failed { sense }`.
- A **`SampleStore`** is an append-only, crash-safe file of samples with an
  in-memory index by LBA. The byte layout is in [FORMAT.md](FORMAT.md). A torn
  last record is truncated on open; damaged records in the middle are skipped and
  reported. `StoreSet` merges several stores (e.g. two drives) without copying;
  `import_from` copies one store into another.
- A **`SectorCheck`** says whether a sector is `Valid`, `Invalid` or `Unknown`
  and may repair it given an erasure map. The CD codec (ECMA-130 EDC + P/Q ECC)
  will implement it; `NoCheck` is the fallback when nothing can be checked.

```rust
pub trait SectorCheck {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult;            // Valid | Invalid | Unknown
    fn repair(&self, lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult; // Repaired | Failed | Unsupported
}
```

## Algorithm (per LBA, cheapest first)

1. **Verified** — any sample whose bytes check `Valid` (identical byte strings are
   checked once; cleanest sample first).
2. **Repaired (sample ECC)** — `repair` each sample with its own C2 bits as
   erasures.
3. **Weighted vote** — per byte, each sample votes for its value: C2-clean bytes
   weigh 16, C2-flagged bytes 1, bytes from reads without C2 8. A byte is
   *low-confidence* if the winner holds < 75 % of the weight or < 4 weight. The
   vote is checked (**Repaired, vote**), then repaired with the low-confidence
   bytes as erasures, then with the 1, 2, 4, … 64 least reliable bytes erased
   (generalized minimum distance decoding) (**Repaired, vote ECC**).
4. **Bounded search** — positions where two or more values have at least the
   minimum support are candidates; the 24 most uncertain are varied over their
   top 3 values. Combinations are enumerated best-first by summed −ln p (each
   exactly once) up to a budget (default 2^12). A candidate is accepted when it
   checks `Valid`, or when `repair` with the remaining erasures makes it `Valid`
   (**Searched { candidates_tried }**).
5. Otherwise **BestGuess** (the vote, with per-byte confidence) or **NoData**.

Every result records which samples contributed.

## Guarantees

- Verified, Repaired and Searched are reported only when the checker returned
  `Valid` for exactly the bytes that are output. `Unknown` never promotes a
  sector. Every claimed repair is re-checked; repairs that do not check `Valid`
  are discarded and counted (`repairs_rejected`).
- The remaining risk is the checker's own false-positive rate times the number of
  checks per sector (at most `search_budget` candidates, each with up to two
  repairs, plus a few). With a 32-bit EDC alone that is about 2^12 × 3 / 2^32 ≈
  3·10^-6 per searched sector; a checker that also verifies the P/Q syndromes
  lowers it far further. Lower `search_budget` for a stricter bound.
- Only values that some sample actually returned are tried. The search never
  invents bytes; repair does, within the checker's code.

## Outputs

`merge_range` streams results in LBA order to sinks and returns per-sector
summaries and totals; `merge_to_files` writes:

- the **merged image**, raw sectors of the store's sector size, LBA `first` at
  offset 0 (no user-data extraction); NoData sectors are zero-filled, BestGuess
  sectors are written as voted;
- a **GNU ddrescue mapfile**: Verified/Repaired/Searched `+`; BestGuess and
  read-without-data `-`; LBAs never read `?`;
- a **JSONL report**, one object per LBA (class, method, samples, contributors,
  rescuing pass, candidates tried, low-confidence byte runs);
- a **summary JSON**: counts per class, samples per pass and source, how many
  sectors each pass rescued (`rescue_curve`).

Outputs must be regular files or not exist; device nodes are always refused and
existing files are replaced only on request.

`plan_retries` lists the LBAs still worth re-reading (everything not Verified by
default) as ranges, optionally skipping recovered sectors or sectors that already
have many samples, and joining ranges across small gaps.

## Limits

- Quality depends on the checker. With `NoCheck` (audio, unknown modes) the
  engine can only vote: every sector is BestGuess, even when all reads agree.
- A byte value that no read ever returned can only come from `repair`.
- Pass numbers are compared as numbers across stores; give passes of different
  drives distinct numbers if per-drive rescue statistics matter.
- The store has no lock and no timestamps yet; one writer per file.
- The search varies at most `max_search_positions` positions; when samples
  disagree on many more bytes, the rest stay at the vote.

## Tests

All tests are deterministic (seeded SplitMix64) and std-only. A mock sector code
(header LBA, 16 interleaved XOR parity groups, CRC-32) and a damaged-sector
simulator (garbled bytes, C2 on most but not all of them, C2 false positives,
failed reads, persistent damage) show that merged reads recover sectors no single
read can, that the search finds the right combination, that nothing wrong is ever
reported as recovered, that stores survive torn writes and bit rot, that stores
from two drives merge, that the mapfile parses back with `drivesalvage-image`, and
that the recovered count never drops as passes are added.

## Provenance

Our own design from public sources: MMC-6 draft (T10/1836-D) for the READ CD C2
layout, GNU ddrescue manual 1.30 chapter 8 (through `drivesalvage-image`),
Lin & Costello, *Error Control Coding* (2nd ed.) and Forney, "Generalized minimum
distance decoding" (IEEE Trans. Inf. Theory 12(2), 1966) for erasure decoding,
and the CRC-32/ISO-HDLC catalogue entry. No other recovery tool's source code,
firmware or vendor tool was read.
