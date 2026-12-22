<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage ECC format, version 1

Normative description of the error-correction data written by
`drivesalvage ecc create` (a *sidecar* file) and `drivesalvage ecc augment`
(an *augmented* image: the image followed by its ECC area). Implemented in
`crates/ecc/src/format.rs`; a reader that follows this document can verify and
repair without our code.

Provenance: our own design. The idea of spreading each codeword across
"layers" of the medium, so that a contiguous scratch costs a codeword at most
one or two symbols, is described in the public dvdisaster documentation; no
dvdisaster code was read. The Galois field and Reed-Solomon generator follow
the public *dvdisaster Reed-Solomon Codec specification v1.01* (appendix C), so
the same field tables serve both formats.

All integers are little-endian. Offsets are in bytes from the start of a block.

## 1. Terms

| Symbol | Meaning |
|---|---|
| `B` | block size in bytes: 512 to 65536, a multiple of 16 (2048 for ISO images and every augmented image, 2352 for raw CD BIN images) |
| `N` | exact size of the protected data in bytes (`data_bytes`) |
| `D` | data blocks, `ceil(N / B)`; the last block is padded with zero bytes for every calculation |
| `m` | parity layers (roots), 1 to 254 |
| `L` | blocks per layer (rows), `ceil(D / (255 - m))` |
| `k` | data layers, `ceil(D / L)`; `k + m <= 255` |
| `T` | blocks of one checksum-table copy, `ceil((D + m*L) / E)` with `E = (B - 32) / 4` |

A writer chooses `L` and `k` exactly as above; a reader rejects a header whose
numbers differ (`D = ceil(N/B)`, `1 <= L <= D`, `ceil(D/L) = k`).

## 2. Codewords

Data block `i` (0-based) sits in row `i mod L`, data layer `floor(i / L)`.
Positions `(row, layer)` with `layer * L + row >= D` are padding and count as
zero blocks; they are never stored.

For every row `r` and every byte position `j` (0 <= j < B), the bytes

    data[0][r][j], ..., data[k-1][r][j], parity[0][r][j], ..., parity[m-1][r][j]

form one systematic, shortened Reed-Solomon codeword of length `n = k + m`
over GF(2^8):

* field polynomial `x^8 + x^7 + x^2 + x + 1` (0x187), primitive element
  `alpha = 2`;
* generator `g(x) = prod_{i=0}^{m-1} (x - beta^(112 + i))` with
  `beta = alpha^11` (first consecutive root 112, primitive 11: the CCSDS
  parameters);
* the codeword polynomial is `c(x) = sum c_t x^(n-1-t)`: the data symbols
  are the high-order coefficients (layer 0 first), parity symbol `p` is the
  coefficient of `x^(m-1-p)`, and `c(x)` is a multiple of `g(x)`.

The header records polynomial (0x0187), first root (112) and primitive (11); a
reader refuses other values.

Because a row takes one block from each layer, a contiguous run of up to
`m * L` damaged blocks (an `m/(k+m)` share of the medium) costs each codeword
at most `m` symbols and is repairable when the positions are known.

## 3. ECC area layout

The area is a sequence of `2 + 2T + m*L` blocks:

| Area block | Content |
|---|---|
| 0 | header (copy 1) |
| 1 .. T | checksum table, copy A |
| 1+T .. T+m*L | parity: parity layer `p`, row `r` at `1 + T + p*L + r` |
| 1+T+m*L .. 2T+m*L | checksum table, copy B |
| 1+2T+m*L | header (copy 2) |

A *sidecar* file is exactly the area (file offset 0). An *augmented* image is
the `D` data blocks (here `B = 2048` and `N = 2048 * D`) followed by the area
starting at block `area_start` (normally `D`; a reader accepts
`D <= area_start <= D + 1024`). Blocks between `D` and `area_start`, if any,
are not covered.

## 4. Header

The first 256 bytes of a header block; the rest of the block is zero.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `DSALVECC` |
| 8 | 2 | format version, 1 |
| 10 | 1 | kind: 1 sidecar, 2 augmented |
| 11 | 1 | 0 |
| 12 | 4 | header length, 256 |
| 16 | 4 | `B` |
| 20 | 2 | `k` |
| 22 | 2 | `m` |
| 24 | 8 | `L` |
| 32 | 8 | `D` |
| 40 | 8 | `N` |
| 48 | 4 | `E`, checksum entries per table block |
| 52 | 4 | `T` |
| 56 | 2 | field polynomial, 0x0187 |
| 58 | 1 | first consecutive root, 112 |
| 59 | 1 | primitive, 11 |
| 60 | 1 | checksum algorithm, 1 = CRC-32C |
| 61 | 3 | 0 |
| 64 | 8 | `set_id` |
| 72 | 8 | `area_start` in blocks (sidecar: 0) |
| 80 | 8 | area blocks, `2 + 2T + m*L` |
| 88 | 32 | image digest (section 6) |
| 120 | 8 | creation time, seconds since 1970 (informational) |
| 128 | 32 | creating tool, UTF-8, zero padded (informational) |
| 160 | 92 | 0 |
| 252 | 4 | CRC-32C of bytes 0..252 |

`set_id` is the first 8 bytes (as a little-endian u64) of
`SHA-256(digest || L as u64 LE || m as u16 LE || kind as u8)`. It ties table
blocks to their header.

A reader trusts nothing before the CRC matches, then checks every derived
value (section 1, `E`, `T`, area blocks, `area_start`). A version other than 1
is reported as unsupported, not as damage.

Finding the header: sidecar, area block 0, else the last block of the file
(trying each valid block size). Augmented image: the block given by the ISO
9660 primary volume descriptor's volume size (sector 16, bytes 80..84, LE)
and that value + 150, then the last 16 blocks of the image file (copy 2), then
(optionally, `--scan`) every 2048-byte block. A header found as copy 2 locates
the area at `found - (1 + 2T + m*L)`.

## 5. Checksum table

One CRC-32C (Castagnoli, reflected, init and final XOR 0xFFFFFFFF; check value
of `"123456789"` is 0xE3069283) per block, over the full `B` bytes (the last
data block zero padded): entries `0 .. D-1` for the data blocks, then entry
`D + p*L + r` for parity layer `p`, row `r`.

Table block `t` holds entries `t*E .. t*E+E-1` as u32 (unused entries zero)
and a 32-byte trailer at offset `B - 32`:

| Trailer offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `DSECCTBL` |
| 8 | 8 | `set_id` |
| 16 | 8 | table block index `t` |
| 24 | 1 | copy: 0 = A, 1 = B |
| 25 | 3 | 0 |
| 28 | 4 | CRC-32C of the block's bytes `0 .. B-4` |

A table block counts only if magic, `set_id`, index and CRC match; copy A and
copy B are interchangeable. Entries whose table block is lost in both copies
are *unverified*.

## 6. Image digest

SHA-256 over the concatenation of the SHA-256 digests of consecutive 16 MiB
(16,777,216-byte) chunks of the `N` data bytes (the last chunk may be
shorter). The chunks can be hashed in parallel. After a complete repair the
digest must match before anything is reported as repaired.

## 7. Verification and repair (informative)

1. Each data and parity block is an *erasure* if its CRC does not match, it is
   beyond the end of the file, or a ddrescue mapfile marks any of its bytes not
   finished (`+`). Unverified blocks are treated as suspect.
2. Per row, with `e` erasures (data and parity), `e <= m` is solvable: the
   erased symbols follow from the first `e` syndromes; the remaining `m - e`
   syndromes (up to 4 are used) must then be zero for every byte position,
   which confirms the solution and the unverified blocks.
3. A rebuilt block is written only if its CRC matches the table (or, for an
   unverified block, the spare syndromes confirm it). Rows with `e > m`, an
   inconsistent solution, or a CRC mismatch are reported and left untouched;
   the tool never writes data it cannot confirm.

## 8. Versioning

A reader must refuse versions it does not know. Additions that an older reader
can safely ignore use reserved (zero) header bytes and do not change the
version; anything that changes the meaning of existing fields, the layout or
the code increments it.

## Appendix: dvdisaster RS02 augmented images (read and written)

Not our format: dvdisaster's, implemented in `crates/ecc/src/rs02.rs` from the
public *dvdisaster Reed-Solomon Codec specification v1.01*
(<https://dvdisaster.jcea.es/downloads/codecs.pdf>, chapter 3 and appendices A
and C). It uses the same field and generator as section 2 (`n = 255`, no
shortening). Summary, in 2048-byte sectors, for an ISO of `s` sectors with `k`
roots (`n = 255 - k` data layers):

| Value | Definition |
|---|---|
| CRC sectors `c` | `ceil(4s / 2048)` |
| protected `P` | `s + 2 + c` (ISO, first header, CRC sectors) |
| layer size `ls` | `ceil(P / n)` |
| parity sectors `E` | `k * ls` |
| modulus `2^p` | `p = max(5, ceil(log2(E / 40)))` |
| first copy `F` | `ceil(P / 2^p) * 2^p` (no layout if `F > P + E`) |
| copies `C` | `floor((P + E - F) / (2^p - 2)) + 1` |
| added | `2 + c + E + 2C` (`sectorsAddedByEcc`) |

* Data layer `j`, row `i` is sector `j * ls + i`; sectors `>= P` and the
  first header (`s`, `s + 1`) count as zero in every codeword.
* Parity layer `q`, row `i` (linear index `x = q * ls + i`, `b = F - P`): sector
  `P + x` if `x < b`, else `P + x + 2 * floor((x - b) / (2^p - 2)) + 2`. Header
  copies sit at `F + t * 2^p`, `t < C`.
* CRC area (from sector `s + 2`): the CRC32 (zlib CRC-32 without the final
  XOR) of every ISO sector, ordered by row starting at row
  `f + 1` with `f = (s + 2) mod ls`, wrapping, then by data layer; the rest of
  the last sector is filled with `GPL\0`.
* Header (appendix A, 4096 bytes, little-endian, natural alignment): cookie
  `*dvdisaster*`, method `RS02`, `mediumFP` = MD5 of sector 16, `mediumSum` =
  MD5 of the ISO, `eccSum` = MD5 of the 16-byte MD5s of the parity layers in
  order (each over its `ls` sectors in row order), `sectors` = `s`,
  `dataBytes` = `n`, `eccBytes` = `k`, `fpSector` = 16, `selfCRC` = the sector
  CRC32 of the header with the field set to `0x4c5047`, `crcSum` = MD5 of the
  CRC sectors, `inLast` = 2048, `sectorsAddedByEcc` at byte 128; bytes
  2048.. hold the CRC32s of row `f` (data layers in order, ISO sectors only),
  the rest is zero. Every copy is identical.

Facts beyond the specification, observed black-box on images that dvdisaster
0.79.10 made from generated ISOs (no dvdisaster code read): the minimum
`p = 5`; the refusal when `F > P + E`; the medium test `s + added <=
capacity`; the header's CRC row and zero fill; identical copies; the meaning of
`eccSum` and `crcSum` above. The specification's own example (section 3.4,
295,000 sectors on a CD: 45 roots, `ls` 1,408, `p` 11, 31 copies, 64,001
added sectors; parity layer 3, row 17 at sector 299,824) is a unit test.
