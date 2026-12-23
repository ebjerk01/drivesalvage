<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# File backup repository format, version 1

The on-disk format of `drivesalvage backup` repositories
([FBACKUP.md](FBACKUP.md)). It is our own design; integers are
little-endian; ids are SHA-256 (FIPS 180-4) digests, written as 64
lower-case hex digits in names and JSON.

```text
REPO/config.json            what kind of repository this is (written last by init)
REPO/README.txt             a note for people
REPO/packs/ab/<id>.pack     pack files, in folders by the first two hex digits
REPO/packs/ab/<id>.ecc      optional parity sidecar of the pack
REPO/index/<id>.idx         index files
REPO/snapshots/<id>.snap    snapshot files
REPO/tmp/                   files being written (removed by the next writer)
REPO/lock                   lock file (flock: exclusive for run, prune,
                            verify --repair; shared for readers)
```

Every file except `config.json`, `README.txt` and `lock` is named by the
SHA-256 of its content (index files: of their content without the final
32 bytes, which hold that same digest) and never changes after it is
written. A reader recomputes and compares.

## Writing order (crash safety)

Every file is written into `tmp/`, synced (`fsync`), renamed to its final
name and its folder synced. A backup run writes, in this order:

1. pack files (and their parity sidecars);
2. an index file listing the blobs of those packs (every 32 packs and at
   the end, also when the run is stopped);
3. the snapshot file.

A run that dies leaves at most files in `tmp/` and packs no index names.
Neither is visible to readers; the next writer empties `tmp/`, `prune`
deletes unindexed packs and `verify --repair` can index them instead.
`prune` writes new packs and a complete new index before it deletes
snapshot files, old index files and packs, in that order.

## `config.json`

```json
{
  "format": "drivesalvage-fbackup",
  "version": 1,
  "flags": 0,
  "id": "<32 random hex digits>",
  "created": "2026-12-23T10:00:00Z",
  "chunker": {"min": 262144, "avg": 1048576, "max": 4194304},
  "compression": "lz4",
  "pack_size": 16777216,
  "parity": {"roots": 32, "block_size": 4096}
}
```

- `version` is the format version; readers refuse other versions.
- `flags` are feature bits. None are defined; **bit 0 is reserved for
  encryption**. Readers refuse any bit they do not know. The optional
  `encryption` object is reserved for its parameters and must be absent in
  version 1. The pack, index and blob headers each carry a 16-bit flags
  field for the same purpose (all zero in version 1).
- `chunker`: chunk size limits (bytes); `avg` is a power of two from 4 KiB
  to 16 MiB. All backups into one repository cut the same way.
- `compression`: what new blobs use (`none`, `lz4`, `deflate`); each blob
  records its own.
- `pack_size`: packs are finished when they reach this size.
- `parity`: absent, or the Reed-Solomon parity of packs (below).

## Chunking

File content is cut with FastCDC (Xia et al., USENIX ATC 2016): a Gear
rolling hash `fp = (fp << 1) + G[byte]` (64-bit, wrapping), started fresh
at `min` bytes into the chunk; a cut after byte `i` when `fp & M == 0`,
with `M` = the top `log2(avg) + 2` bits set while the chunk is shorter
than `avg`, and the top `log2(avg) - 2` bits after that; a forced cut at
`max` and at the end of the file. `G[i]` is the first 8 bytes
(little-endian) of SHA-256(`"drivesalvage-fbackup gear v1"` || byte `i`).

## Blobs

A blob is a chunk of file content (`kind` 0, data) or a folder listing
(`kind` 1, tree). Its id is the SHA-256 of its plain (uncompressed) bytes.
It is stored as a 48-byte header and the stored bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic `DSFB` |
| 4 | 1 | kind: 0 data, 1 tree |
| 5 | 1 | compression: 0 none, 1 LZ4 block, 2 raw deflate (RFC 1951) |
| 6 | 2 | flags (0) |
| 8 | 4 | plain length (at most 256 MiB) |
| 12 | 4 | stored length (at most 256 MiB) |
| 16 | 32 | id |

A blob is only compressed when that saves at least 1/32 of it.

## Packs

| Part | Content |
|---|---|
| header (16 bytes) | magic `DSFBPACK`, version u16 (1), flags u16 (0), reserved u32 |
| blobs | header and stored bytes of each blob, one after the other |
| table | per blob 56 bytes: its 48-byte header and its offset u64 in the pack |
| footer (56 bytes) | table offset u64, blob count u32, reserved u32, SHA-256 of the table, magic `DSFBEND\0` |

The pack id is the SHA-256 of the whole file. The blob headers make a pack
readable without its table: `verify --repair` scans for them when the
table is damaged and keeps only blobs whose content matches their id.

### Parity

With `parity` in `config.json`, every pack `P.pack` has a sidecar
`P.ecc`: a drivesalvage ECC sidecar file ([ECC-FORMAT.md](ECC-FORMAT.md))
of the pack with `roots` parity layers and `block_size`-byte blocks. Its
per-block CRC-32C locates damaged blocks and Reed-Solomon erasure decoding
rebuilds them. A repair is accepted only when the result hashes to the
pack id.

## Index files

| Part | Content |
|---|---|
| header (24 bytes) | magic `DSFBIDX\0`, version u16 (1), flags u16 (0), reserved u32, entry count u64 |
| entries (84 bytes each) | blob id (32), pack id (32), offset u64, stored length u32, plain length u32, kind u8, compression u8, reserved u16 |
| trailer (32 bytes) | SHA-256 of everything before it; also the file name |

The repository's index is the union of all index files. A blob may be
listed more than once (after a prune or a repair); any intact copy will do.

## Trees (folder listings)

A tree blob is JSON: `{"nodes": [NODE, ...]}`, nodes sorted by the bytes
of their names, names unique, never empty, `.`, `..` or containing `/` or
NUL. A node:

| Field | Meaning |
|---|---|
| `name` | the name (UTF-8; lossy when the real name is not) |
| `name_hex` | the exact name bytes in hex, when they are not UTF-8 |
| `kind` | `file`, `dir`, `symlink`, `fifo`, `socket`, `chardev`, `blockdev` |
| `mode`, `uid`, `gid` | `st_mode`, owner, group |
| `size` | file bytes stored (the sum of its chunk lengths) |
| `mtime`, `ctime` | nanoseconds since 1970 (UTC); `atime` is not recorded |
| `inode`, `dev`, `nlink`, `rdev` | from lstat, to recognise unchanged files |
| `link` | files only, when `nlink` > 1: the hard link group `[dev, inode]` (two integers) |
| `content` | file chunks in order, each `"<id>:<length>"` |
| `subtree` | folder: the id of its tree blob |
| `target`, `target_hex` | symlink target (as for names) |
| `xattrs` | `[{"name", "name_hex"?, "value": hex}]` |
| `unreadable` | `[[offset, length], ...]` of the file that could not be read from the source (stored as zeros) |
| `error` | why the entry could not be backed up completely |

A folder on another file system skipped with `--one-file-system` has an
empty subtree.

### Hard link groups

`link` was added after the first release of version 1; listings without
it read as before (no groups), and a listing without any group is written
byte for byte as before. File nodes of the same root entry (source) with
the same `link` were one file at backup time and are restored as hard
links of each other; the same `link` under different root entries means
nothing. A reader links two names only when their `size` and `content` are
equal, and ignores `link` on anything but a file. A node may carry `link`
while the other names of its file were not backed up (they were outside
the source or excluded); it is then a plain file. A snapshot whose
listings have any `link` sets snapshot flag bit 1 (below), so that readers
from before hard link support refuse it instead of silently restoring the
names as separate files.

## Snapshots

A snapshot file is pretty-printed JSON:

| Field | Meaning |
|---|---|
| `format` | `drivesalvage-fbackup-snapshot` |
| `version`, `flags` | 1; flags as below |
| `time`, `time_ns` | start of the run (RFC 3339 UTC, and nanoseconds) |
| `hostname`, `username` | where and who |
| `paths` | the sources, absolute |
| `tree` | id of the root listing: one node per source, named by its last path component |
| `parent` | the snapshot used to skip unchanged files |
| `job`, `tags` | the job name, tags |
| `complete` | false when some source could not be read completely |
| `errors`, `errors_total` | the first 1000 problems (`path`, `error`, `unreadable_bytes`) and their count |
| `stats` | counters of the run (files, bytes, new and known blobs, bytes stored, seconds, `files_linked`, ...) |

Snapshot flags: bit 0 (`0x0001`) is reserved for encryption; bit 1
(`0x0002`) means some listings of the snapshot have hard link groups
(`link`). A reader refuses a snapshot with any bit it does not know; this
version knows bit 1. Snapshots without hard links have flags 0 and are
readable by every version-1 reader. Unknown fields of `stats` are ignored
and missing ones are 0.

## Limits readers enforce

Blobs at most 256 MiB; a stored blob may not claim more plain bytes than
its compression can produce (LZ4 256:1, deflate 1100:1); packs at most
4 GiB; index files at most 1 GiB; snapshot files at most 64 MiB; folder
nesting at most 512 levels. Anything else that does not parse is reported
as damaged, never trusted.
