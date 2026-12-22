<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Recovery project format (`.dsr`), version 1

A recovery project keeps everything a disc recovery learned, in one directory:
every read attempt of every drive (with C2 pointers, sense data and timestamps),
which drives were used and with which settings, the disc layout, the current best
image with a ddrescue mapfile and a per-sector confidence and provenance report,
checksums of all of it, and a case log. A project can be stopped, moved, resumed,
extended with reads from other drives or days, and checked for bit rot.

Our own design. Public descriptions of other preservation formats (AaruFormat,
the redump file set) were read for ideas; no code or layout was taken.

The key words MUST, SHOULD and MAY are used as in RFC 2119.

## 1. Directory layout

A project is a directory, conventionally named `NAME.dsr`:

```
NAME.dsr/
  manifest.json            what the project holds (section 2); the only entry point
  manifest.json.tmp        only during or after an interrupted manifest update
  LOCK                     only while a writer has the project open (section 8)
  events.jsonl             the case log (section 6)
  observations/
    log-0001.dsm           observation logs: sample stores (section 3)
  resolved/
    gen-000003/            the current resolution (section 5)
      image
      image.map
      report.jsonl
      summary.json
  extra/                   opt-in measurement data (section 7)
```

Only files named by the manifest are part of the project. The names above are
the ones this version writes; a reader MUST take paths from the manifest, not
assume them.

Every path in the manifest is relative to the project directory and MUST consist
only of normal components: not empty, not absolute, no `.` or `..`, no
backslash. A reader MUST refuse a manifest with any other path, so that a
manifest can never direct a tool at a device node (`/dev/sda`) or a file outside
the project. Files named by the manifest MUST be regular files (a reader refuses
symlinks, devices and directories in their place).

## 2. `manifest.json`

UTF-8 JSON (RFC 8259), one object, at most 64 MiB. Written pretty-printed with a
trailing newline; readers MUST NOT depend on formatting or key order.

Times are RFC 3339 UTC strings (`2026-12-19T19:47:03Z`). LBA ranges are
`[first, end)` pairs of signed integers (`end` exclusive).

### Forward compatibility

Every object in the manifest MAY carry members this version does not define. A
reader MUST ignore members it does not know; a writer that rewrites the manifest
MUST keep them, unchanged, in the same object. Absent optional members mean
"unknown"; a writer SHOULD omit them rather than write `null`.

### 2.1 Top level

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `format` | string | yes | always `"drivesalvage-recovery-project"` |
| `format_version` | integer | yes | `1`. A reader MUST refuse a version it does not know (0 or newer). |
| `created` | time | yes | when the project was created |
| `updated` | time | yes | when the manifest was last written |
| `generation` | integer | yes | incremented on every manifest write (1 after creation) |
| `tool` | object | yes | `{ "name", "version" }` of the tool that wrote the manifest last |
| `medium` | object | yes | section 2.2 |
| `options` | object | no | opt-in preservation, section 2.3; absent = all off |
| `layout` | object | no | sessions and tracks, section 2.4 |
| `drives` | array | no | section 2.5; absent = `[]` |
| `passes` | array | no | section 2.6; absent = `[]` |
| `observations` | array | yes | observation logs, section 2.7; at least one |
| `resolved` | object | no | the current resolution, section 2.9 |
| `extras` | array | no | opt-in files under `extra/`, tracked files (section 2.8) |
| `events` | string | yes | path of the case log, `"events.jsonl"` |

### 2.2 `medium`

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `kind` | string | yes | `cd`, `dvd`, `bd`, `hd-dvd`, `other` or `unknown` |
| `sector_size` | integer | yes | bytes per observed sector, 1..=65536: `2352` raw CD, `2048` cooked (user data), other values for other media. One per project. |
| `lba_range` | `[first, end)` | no | the medium's LBAs (READ CAPACITY or TOC), the default merge range |

### 2.3 `options`

Opt-in ("grey") data: subchannel and timing data can be significant for copy
protection. A writer keeps them only if the operator asked for them when the
project was created; both default to `false`.

| Member | Type | Meaning |
|---|---|---|
| `preserve_subchannel` | bool | keep record extensions 1 and 2 (subchannel) and `extra/` files of role `subchannel` |
| `preserve_timing` | bool | keep record extension 3 (read duration) and `extra/` files of role `timing` or `dpm` |

### 2.4 `layout`

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `source` | string | yes | `toc` (READ TOC), `import`, `user`, ... |
| `sessions` | array | no | `{ "number": 1.., "leadout"?: LBA, "disc_type"?: byte }` ascending; `disc_type` is the TOC A0h PSEC byte (00h CD-DA/CD-ROM, 10h CD-I, 20h CD-ROM XA) |
| `tracks` | array | no | ascending, see below |
| `raw` | any | no | the drive's answers as read (formatted/raw TOC, session info), verbatim |

Track: `number` (1..=99), `session`, `mode` (`audio`, `mode1`, `mode2`, or `data`
when the data mode is unknown), `control` (optional, Q CONTROL nibble), `start`
(LBA of index 01), `end` (one past the last LBA: next track's start or the
lead-out).

### 2.5 `drives`

One object per drive that contributed observations.

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `id` | integer | yes | unique in the project; referenced by passes |
| `identity` | string | yes | the drive identity string the observation records carry; unique in the project |
| `vendor`, `product`, `revision`, `serial` | string | no | INQUIRY vendor, product, revision (firmware) and unit serial |
| `read_offset` | integer | no | read offset in audio samples, if measured |
| `first_seen` | time | no | when the drive was first recorded |
| `identify` | any | no | the full identify report as the tool printed it |

### 2.6 `passes`

A pass is one run over (part of) the medium by one drive with one set of
settings, or one import. Its `id` is the pass number stored in each of its
observation records. **Pass ids are unique across the whole project**: two
drives, or two imported stores, never share a pass number. (In a bare sample
store, pass numbers restart per store; imports remap them, section 4.4.)

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `id` | integer | yes | from 1, unique |
| `drive` | integer | no | drive `id`, when one drive produced the pass |
| `kind` | string | yes | `read`, `import-store`, `import-image`, or `adopted` (records found after a crash without a manifest entry, section 4.2) |
| `log` | string | yes | path of the observation log holding its records |
| `started`, `ended` | time | no | |
| `samples` | integer | no | records of this pass (recounted on every commit) |
| `settings` | object | no | below; absent members = unknown |
| `source` | any | no | imports: where the records came from (file name, original pass and drive) |

`settings`:

| Member | Type | Meaning |
|---|---|---|
| `read_method` | string | the read method string of its records (e.g. `read-cd-raw-c2`) |
| `mode` | string | `raw` or `cooked` |
| `speed_requested_kbps` | integer | requested speed in kB/s; 0 = the drive's choice |
| `c2` | string | C2 field requested: `none`, `flags`, `flags-and-block-error` |
| `c2_order` | string | C2 bit order: `msb` or `lsb` |
| `c2_shift` | integer | C2 byte shift applied |
| `drive_retry_count` | integer | the drive's own read retry count (MODE SENSE page 01h) as found |
| `max_samples` | integer | LBAs with at least this many samples were skipped |
| `chunk` | integer | sectors per forward read command |
| `reverse` | bool | retries ran from the last LBA down |
| `range` | `[first, end)` | LBAs the pass covered |
| `timeout_s` | integer | read command timeout, seconds |

### 2.7 `observations`

Each entry describes one observation log (section 3). The **last** entry is the
active log, the only one a writer appends to; earlier ones are closed and never
change.

| Member | Type | Req. | Meaning |
|---|---|---|---|
| `path` | string | yes | e.g. `observations/log-0001.dsm`; unique |
| `store_version` | integer | yes | the log's sample store format version (1 or 2) |
| `sector_size` | integer | yes | MUST equal `medium.sector_size` |
| `records` | integer | yes | records in the committed part |
| `committed_bytes` | integer | yes | bytes of the file (header + records) this manifest commits |
| `checksums` | chunks | yes | checksums of the first `committed_bytes` bytes |

### 2.8 Checksums and tracked files

A chunks object: `{ "algorithm": "crc32-iso-hdlc", "chunk_size": N, "sums":
[...] }`. The covered bytes are split into `chunk_size`-byte chunks (the last may
be shorter; zero bytes give an empty list) and each chunk's CRC-32 is written as
8 lowercase hex digits. CRC-32/ISO-HDLC is the zlib CRC: reflected polynomial
`0xEDB88320`, init and final XOR `0xFFFFFFFF`, check value of `"123456789"` =
`cbf43926`. This version writes `chunk_size` 16777216 (16 MiB); readers MUST use
the value given. A verifier MUST report an `algorithm` it does not know rather
than pass the file (a reader MAY still read the data).

Chunking lets a log's checksums be extended as it grows (only the last partial
chunk is re-read) and localises damage to 16 MiB.

A tracked file (`extras` entries and `resolved.files`): `{ "path", "role",
"size", "checksums" }`, checksums over the whole file of `size` bytes. Roles:
`image`, `mapfile`, `report`, `summary` (resolved files); `subchannel`, `timing`,
`dpm` (extras).

### 2.9 `resolved`

The current resolution: all observations merged into one best image.

| Member | Type | Meaning |
|---|---|---|
| `path` | string | its directory, `resolved/gen-NNNNNN` (six digits, the generation) |
| `generation` | integer | resolution number, 1 for the first merge, +1 per merge |
| `computed` | time | |
| `checker` | string | sector check used: `cd-edc-ecc` (ECMA-130 EDC/ECC with header address check), `cd-edc-ecc-no-address`, `cooked` (the drive's own ECC: a cooked read that returned data is valid), `none` |
| `sector_size` | integer | bytes per sector of `image` |
| `first_lba` | integer | LBA at image byte 0 |
| `end_lba` | integer | one past the last LBA in the image |
| `summary` | object | counts: `sectors`, `recovered`, `verified`, `repaired`, `searched`, `best_guess`, `no_data`, `untried`, `samples`, `data_samples`, `failed_samples` (more MAY appear) |
| `inputs` | array | `{ "path", "records", "committed_bytes" }` of every log as merged. The resolution is **current** when these equal the logs' present `path` and `committed_bytes`; otherwise it is stale (newer observations exist). |
| `files` | array | tracked files with roles `image`, `mapfile`, `report`, `summary` |

## 3. Observation logs

An observation log is a sample store file, version 2 (version 1 is accepted),
specified in [`crates/merge/FORMAT.md`](../merge/FORMAT.md): a 32-byte header
and CRC-protected records. Each record is one read attempt of one LBA: pass
number, drive identity, requested speed, read method, the sector bytes and C2
bitmap or the sense of a failed read, and (version 2) the time of the read and
tagged extensions (full subchannel, Q subchannel, read duration, full sense
data, C2 block-error bytes).

In a project:

- every committed record's `pass` MUST be listed in `passes` with `log` = this
  log's path; a writer lists a pass no later than in the commit that covers its
  records (records of an unlisted pass can exist only beyond `committed_bytes`,
  after a crash, and are adopted, section 4.2);
- the record's drive identity is the `identity` of the pass's drive (for
  `read` passes);
- records carry grey extension tags (1, 2: subchannel; 3: read duration) only if
  the corresponding option is on; a writer strips them from records it imports
  otherwise;
- extension tags a reader does not know are kept and copied unchanged.

Logs only grow. The manifest commits a prefix of each log (`committed_bytes`);
bytes beyond it are uncommitted (section 4).

## 4. Writing, committing and crash recovery

### 4.1 Commit protocol

A writer:

1. takes the lock (section 8);
2. appends records to the active log, one `write` per batch, and `fsync`s it;
3. extends the log's chunk checksums to the new length;
4. writes the new manifest (`committed_bytes`, `records`, `checksums`, recounted
   pass `samples`, `generation` + 1, `updated`) to `manifest.json.tmp`,
   `fsync`s it, renames it over `manifest.json`, and `fsync`s the directory.

The rename is the commit point. A crash at any step leaves either the old or the
new manifest, both complete. The writer commits at the end of every pass, and
after imports and merges.

### 4.2 Opening for writing (recovery)

A writer opening a project MUST, before changing anything else:

1. take the lock;
2. delete a leftover `manifest.json.tmp` (an interrupted update; the previous
   manifest stays authoritative) and note it in the case log;
3. load and check the manifest (section 9.1);
4. for each observation log, scan it (FORMAT.md recovery rules) and **refuse to
   open** the project, changing nothing, if
   - the file is shorter than `committed_bytes` (committed data is missing), or
   - its valid records end before `committed_bytes` (a torn or damaged record
     inside the committed part; truncating would destroy committed data);
5. on the active log only, truncate a torn tail (bytes after the last valid
   record); by the rule above this is always beyond `committed_bytes`;
6. **adopt** valid records beyond `committed_bytes` (written before a crash
   that hit before the manifest was updated): extend `committed_bytes`,
   `records` and the checksums to cover them, and list each pass number not in
   `passes` as a pass of kind `adopted` (no drive, unknown settings);
7. delete `resolved/gen-*` directories the manifest does not name (an
   interrupted merge);
8. if anything changed, write the manifest (4.1 step 4) and record an
   `open-note` event per action.

Damaged records in the middle of a log (skipped by the scan) are reported, never
removed.

### 4.3 Merging

A merge writes a new `resolved/gen-NNNNNN/` (generation + 1) completely, syncs
it, records its files with checksums, then switches `resolved` in the manifest
(4.1 step 4) and only then deletes the previous generation. A crash leaves the
previous resolution in force; step 7 above removes the unfinished directory.

### 4.4 Imports

Imported data is copied into the active log, so a project never depends on
files outside it. The source is opened read-only.

- **Sample store:** each distinct (source pass, drive identity) pair becomes a
  new project pass of kind `import-store`, numbered from the next free id; its
  `source` records the original file name, pass and drive. Records keep their
  timestamps and extensions (grey ones subject to the options).
- **Image with GNU ddrescue mapfile:** one pass of kind `import-image` and a
  drive with identity `image:<file name>`, read method `import-image`. Per
  sector: mapfile status `+` (finished) gives a data record with the image bytes
  (a `+` sector beyond the end of the image file gives a failed record); `-`,
  `/`, `*` give a failed record; `?` (non-tried) gives no record.
- **Sectors rebuilt from ECC data** (`dsr repair --ecc`, docs/ECC.md): one pass
  of kind `ecc-repair` and a drive with identity `ecc:<file name>` (or
  `ecc:augmented`), read method `ecc-rs`, holding a data record per rebuilt
  sector; the new resolution marks those sectors `"ecc_recovered": true` in
  `report.jsonl` and counts them as `ecc_recovered` in `summary.json`. Readers
  that do not know the kind treat it like any other pass.

## 5. Resolved files

A resolution directory holds:

- `image`: `(end_lba − first_lba) × sector_size` bytes; sector `lba` at byte
  `(lba − first_lba) × sector_size`. Unrecovered sectors hold the best guess or
  zeros.
- `image.map`: GNU ddrescue mapfile (ddrescue manual 1.30, chapter 8) in bytes
  of `image`: `+` recovered (verified, repaired or searched), `-` read but not
  recovered (best guess or no data), `?` never read.
- `report.jsonl`: one JSON object per LBA, ascending:
  `lba`; `class` (`verified`, `repaired`, `searched`, `best_guess`, `no_data`)
  with its details (`method` for repaired; `candidates_tried`, `with_repair`
  for searched; `low_confidence_bytes` for best guess); `mapfile` (the mapfile
  status character); `samples`; `data_samples`; optional
  `malformed_samples`, `rescued_by_pass` (lowest pass that, with all lower
  passes, recovers the sector), `candidates_tried`, `repairs_rejected`;
  `contributors` (`[{ "pass", "drive", "speed_kbps", "method" }]`, the samples
  the result was built from: the per-LBA provenance); and for best-guess sectors
  `low_confidence_runs` (`[[first byte, count], ...]`, from the per-byte
  confidence). Readers MUST ignore members they do not know.
- `summary.json`: counts per class, samples per pass and source, and the
  rescue curve (sectors recovered after each pass).

## 6. `events.jsonl` (case log)

JSON Lines, append-only. Each line: `{"v":1,"ts":TIME,"event":NAME,"data":{...}}`,
written with one `write` on an `O_APPEND` file and synced. A crash leaves at most
a torn last line (no newline, not valid JSON), which readers skip. Events this
version writes: `project-created`, `drive-added`, `read-started`, `read`,
`import-store`, `import-image`, `merged`, `extra-added`, `open-note`. Readers
MUST accept unknown event names and `data` members. The case log is history,
not state: the manifest is authoritative.

## 7. Extra data (`extra/`)

Opt-in measurement data that is not per-read (a subchannel dump, DPM or timing
measurements) is stored as `extra/<name>` and listed in `extras` with role
`subchannel` (requires `preserve_subchannel`), `timing` or `dpm` (require
`preserve_timing`). Files are created new, never overwritten. A writer MUST NOT
store protection-significant data without the option, and MUST store such data
as read, never generated or altered.

## 8. Locking

One writer at a time. A writer creates `LOCK` with `O_EXCL`, containing its
process id and a newline, and removes it when done. If `LOCK` exists and names a
process that no longer runs (on Linux: no `/proc/<pid>`), or holds no valid pid,
it is stale and MAY be removed and retaken; otherwise opening for writing fails.
Readers do not take the lock and never change the project.

## 9. Reading and verifying

### 9.1 Manifest checks (every reader)

Refuse the project if: `manifest.json` is missing, not a regular file, larger
than 64 MiB or not valid JSON; `format` differs; `format_version` is 0 or newer
than supported; `medium.sector_size` is out of range; any path is not a plain
relative path (section 1); `observations` is empty, lists a path twice, or has
a `sector_size` other than the medium's; a drive id or pass id repeats; a pass
names an unknown drive or log.

### 9.2 Reader algorithm

1. Read and check `manifest.json` (9.1). Ignore `manifest.json.tmp` and `LOCK`.
2. For each entry of `observations`, open the file and read only its first
   `committed_bytes` bytes as a sample store (FORMAT.md). Bytes beyond are
   uncommitted: a reader MAY show them, but MUST NOT rely on them.
3. Group records by LBA across all logs. Look up each record's `pass` in
   `passes` for its drive and settings.
4. For the resolved image, use `resolved.files` (roles `image`, `mapfile`,
   `report`), and compare `resolved.inputs` with the logs to tell whether it is
   current.
5. To check integrity, recompute the chunk checksums (9.3).

### 9.3 `verify`

A verifier changes nothing and reports **errors** (data damaged or missing) and
**warnings** (pending or out of date):

- errors: a log shorter than `committed_bytes`; a committed chunk whose CRC
  differs; a header sector size or version different from the manifest; damaged
  records (CRC or structure) or a torn record within the committed part;
  fewer valid records in the committed part than `records`; a record whose pass
  is not listed (a warning while uncommitted records exist); a pass whose
  `samples` differs from its record count; an unknown checksum algorithm; a
  tracked file missing, not regular, of another size or with a
  differing chunk CRC; an event-log line that is not a JSON object;
- warnings: valid records beyond `committed_bytes` (uncommitted; a writable open
  adopts them); a torn tail beyond `committed_bytes`; a stale resolution; a torn
  last event line; a leftover `manifest.json.tmp`; a `LOCK` file.

## 10. Versioning

- `format_version` increases for changes an older reader would misread: a new
  required member, a changed meaning, a new directory a reader must consult.
- New optional members, event names, pass kinds, extra roles, record extension
  tags and resolved file roles do not change the version; readers ignore what
  they do not know and writers preserve it.
- Observation logs carry their own sample store version; a project can hold
  logs of different store versions (each recorded in `store_version`).
- A writer adding a new log (e.g. for a newer store version) appends it to
  `observations`; it becomes the active log.

## 11. Limits of version 1

- One sector size per project (raw CD and cooked reads of the same disc go to
  two projects).
- BIN/CUE export is single-session.
- The read offset is recorded only if measured; nothing in this version
  measures it.
- Identical reads are stored as separate records (no deduplication).
