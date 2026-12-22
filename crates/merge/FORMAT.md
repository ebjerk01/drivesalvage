<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Sample store format, versions 1 and 2

The sample store keeps every read attempt ("sample") of an optical recovery, so a
recovery can stop and resume, and runs from different drives or days can be
merged. It is also the observation log of the native recovery project format
(`.dsr`, see `crates/dsr/DSR-FORMAT.md`). Our own design.

Version 2 adds a timestamp and tagged extensions to every record. Readers of
version 2 read version 1 files too; a writer appending to a version 1 file
writes version 1 records (without timestamp or extensions).

One file, conventionally `*.dsm`. All integers are little-endian. CRC-32 is
CRC-32/ISO-HDLC (zlib): reflected polynomial `0xEDB88320`, init and final XOR
`0xFFFFFFFF`, check value of `"123456789"` = `0xCBF43926`.

## Header (32 bytes)

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | magic `89 44 53 4D 0D 0A 1A 0A` (`\x89DSM\r\n\x1a\n`) |
| 8 | 2 | format version, `1` or `2` (every record of a file has the file's version) |
| 10 | 2 | header length, `32` |
| 12 | 4 | sector size in bytes, 1..=65536 (2352 raw CD, 2048 cooked, ...) |
| 16 | 4 | flags, `0` (readers reject unknown bits) |
| 20 | 8 | reserved, `0` |
| 28 | 4 | CRC-32 of bytes 0..28 |

A reader rejects a file whose magic, header CRC, header length, sector size or
flags are wrong, and a version greater than it knows.

## Records

Records follow the header back to back until end of file.

| Offset | Size | Field |
|---:|---:|---|
| 0 | 4 | record magic `SMPL` |
| 4 | 4 | body length N, at most 1 MiB |
| 8 | N | body |
| 8+N | 4 | CRC-32 of bytes 4..8+N (length and body) |

### Body

| Size | Field |
|---:|---|
| 8 | LBA, signed (`i64`; negative for the CD lead-in pregap) |
| 4 | pass number (`u32`) |
| 1 | kind: `0` failed, `1` data |
| 1 | flags: data `0x01` = C2 present; failed `0x02` = sense present; other bits `0` |
| 2 + D | drive id: length D (`u16`), UTF-8 |
| 4 | requested speed in kB/s (`u32`, 0 = unknown or maximum) |
| 2 + M | read method: length M (`u16`), UTF-8 |
| S | data only: the sector, S = header sector size |
| ceil(S/8) | data with C2 only: C2 bitmap, one bit per sector byte, most significant bit first (MMC READ CD error field 01b) |
| 3 | failed with sense only: sense key, ASC, ASCQ |
| 8 | version 2 only: time the sample was read, microseconds since 1970-01-01 00:00 UTC (`u64`, 0 = unknown) |
| 4 + E | version 2 only: extension area length E (`u32`), then E bytes of extensions |

The body must be consumed exactly; trailing bytes make the record invalid.

### Extensions (version 2)

The extension area is a sequence of entries, back to back, that must fill it
exactly:

| Size | Field |
|---:|---|
| 2 | tag (`u16`) |
| 4 | value length L (`u32`) |
| L | value |

| Tag | Value |
|---:|---|
| 1 | raw P-W subchannel, 96 bytes as READ CD returns it (sub-channel selection 001b, interleaved) |
| 2 | formatted Q subchannel, 16 bytes (READ CD sub-channel selection 010b) |
| 3 | duration of the read command that returned the sample, microseconds (`u32`) |
| 4 | complete sense data of a failed read, as returned (SPC fixed or descriptor format) |
| 5 | block-error byte(s) of a 296-byte C2 field (MMC error field 10b) |
| 6..=0x7FFF | reserved for future registration |
| 0x8000..=0xFFFF | private / experimental |

Readers keep entries with unknown tags and copy them unchanged when records are
copied to another store; they never change how a record is merged. Tags 1-3 are
protection-significant data (subchannel, timing): a writer adds them only when
the operator asked for them (an explicit option), and records them as read,
never generated or altered.

## Writing and recovery rules

- Writers only append. Each record (or batch of records) is written with one
  `write` at the end of the file; a sample is durable after `fsync`.
- A record is valid if its magic, length bound, CRC and body all check.
- Opening scans the file. At an invalid record the reader searches forward for the
  next offset where a valid record starts:
  - found: the bytes in between are a damaged region, reported and skipped (not
    removed);
  - not found: the bytes to end of file are a torn tail from an interrupted
    write. A writable open truncates them; a read-only open only reports them.
- One writer per file; there is no lock. Combine stores from several readers by
  reading them together or by importing one into another (records are copied, not
  deduplicated).

## Versioning

Incompatible changes increase the version. A new record kind or flag bit is an
incompatible change for readers of older versions (they reject it), so it also
increases the version. A new extension tag is not: readers ignore and preserve
tags they do not know. Version 2 added per-sample timestamps and extensions.
Planned for later versions: drive identity records referenced by index and a
sidecar index for fast opening of very large stores. (In a `.dsr` project, drives
and passes are described by the project manifest; pass numbers are unique across
the project, so passes of different drives never share a number.)
