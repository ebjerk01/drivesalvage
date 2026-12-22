<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-cdsector

Codec for raw 2352-byte CD-ROM sectors: the base for recovering damaged CDs by
reading sectors several times and repairing them ourselves. Std-only, no `unsafe`.

## Model

A raw sector is 12 bytes of sync, a 4-byte header (BCD minute/second/fraction and
the mode byte) and 2336 bytes whose layout depends on the mode:

| Mode | User data | EDC | ECC (RSPC) |
|---|---|---|---|
| Mode 0 | none (all zero) | - | - |
| Mode 1 | 2048 @ 16 | 0..2064 @ 2064 | P 2076..2248, Q 2248..2352 (header included) |
| Mode 2 formless | 2336 @ 16 | - | - |
| Mode 2 Form 1 | 2048 @ 24 | 16..2072 @ 2072 | as Mode 1, header taken as zero |
| Mode 2 Form 2 | 2324 @ 24 | 16..2348 @ 2348, optional | - |

Mode 2 Form 1/2 carry an 8-byte XA subheader (file, channel, submode, coding,
recorded twice); submode bit 5 selects Form 2.

- **EDC** (`edc`): 32-bit CRC with P(x) = (x^16+x^15+x^2+1)(x^16+x^2+x+1), bits LSB
  first, stored little-endian (ECMA-130 14.3).
- **RSPC** (`ecc`): bytes 12..2352 as 1170 16-bit words, two byte planes. 43 P
  codewords RS(26,24) per plane (columns) and 26 Q codewords RS(45,43) per plane
  (diagonals), over GF(2^8) with x^8+x^4+x^3+x^2+1 (ECMA-130 Annex A).
- **Scrambler** (`scramble`): 15-bit LFSR x^15+x+1, preset 1, over bytes 12..2352
  (ECMA-130 Annex B).
- **C2 pointers** (`c2::C2Map`): one flag per byte, 294 bytes, MSB first (MMC READ
  CD); other bit orders and alignments via `C2Map::from_bytes_with`.

## Repair

`repair(&mut sector, Option<&C2Map>)` alternates P and Q passes. Each codeword
corrects one unknown error, or two erasures (C2-flagged bytes), or one erasure that
the second syndrome confirms. A result is accepted **only if the EDC matches**;
then the parity is regenerated. If not, it retries without the C2 flags and with
erasures only; if nothing yields a matching EDC the sector is `Unrepairable` and is
left unchanged. The tests check, over thousands of randomly damaged sectors, that no
outcome is a false `Repaired`.

`analyze(&sector)` classifies without changing anything. Mode detection uses, in
order: a matching EDC, then RSPC syndromes (how many non-zero codewords check out
with and without the header), then the mode byte and the subheader copies, so a
damaged sync, mode byte or subheader copy does not hide a sector's mode.

`synth` builds valid sectors from a seeded PRNG and injects errors, bursts, C2 maps
and header damage, for tests here and in other crates.

## Limits

- Only Mode 1 and Mode 2 Form 1 can be repaired. Form 2 damage is detected (if the
  EDC is recorded) but has no ECC. Mode 2 formless and audio (CD-DA) sectors have no
  EDC or ECC and are reported `Unverifiable`.
- One error or two erasures per codeword. A long burst needs C2 pointers; bursts
  beyond about 172 bytes exceed even that, and combining several reads of the same
  sector is left to the caller.
- The Form 1/Form 2 header (address) is outside the EDC and ECC and is not repaired.
- Lead-in addresses (minute + 0xA0, ECMA-130 14.2) are not decoded.
- CIRC (C1/C2) runs in the drive; this crate sees its output and its C2 flags.

## Sources

ECMA-130, 2nd edition (June 1996), clauses 14, 15, 20, 21, Annexes A and B; MMC-6
(READ CD sector types and C2 error pointers); S. Lin and D. J. Costello, *Error
Control Coding*, 2nd ed. No code from other CD tools was consulted.
