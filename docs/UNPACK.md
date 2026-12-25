<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Damaged archives: `drivesalvage unpack`

`drivesalvage unpack` gets the files out of a damaged archive: a tar, cpio or
zip, also compressed with gzip, bzip2, xz or zstd, LTFS tapes and Microsoft
Tape Format backups (NTBackup, Backup Exec: tapes and `.bkf` files). It reads an
image with holes and reports, for every member, whether it is intact, damaged
(and which bytes are missing) or lost.

Typical cases:

- an old backup tape with bad blocks (`drivesalvage tape read` wrote every
  tape file as `file-NNNN.bin` and listed the bad blocks in `report.json`);
- a `.tar.gz` or `.zip` copied off a failing disk with holes (a GNU ddrescue
  mapfile says which bytes were not rescued);
- a zip whose central directory, at the end, is gone.

```text
drivesalvage unpack info    IMAGE [--map MAPFILE] [--json]
drivesalvage unpack list    IMAGE [--map MAPFILE] [--damaged] [--json]
drivesalvage unpack extract IMAGE -o DIR [--map MAPFILE] [--include-damaged]
                            [--path PREFIX] [--force] [--json]
                            [--progress text|jsonl|none]

  --format tar|cpio|zip|mtf|raw   skip detection (bkf is taken as mtf)
  --next PATH                     MTF: the next medium of a spanned backup
                                  (repeat for each further medium)
```

`IMAGE` is one of:

- an archive file or an image of one. Its mapfile is `--map MAPFILE`, or
  `IMAGE.map` (or the name with `.map` for its extension) next to it;
  `--no-map` ignores that;
- a `file-NNNN.bin` of a `tape read` folder: the bad blocks in that folder's
  `report.json` become holes of the block's length at the right place (the
  blocks are absent from the image, not zero-filled);
- for LTFS and MTF, the `tape read` folder of the tape itself.

Also in the app: **Data tapes & archives → Archives** opens the same inputs
(with **Add next tape/file…** for `--next`), shows the members, the MTF
backup sets and the damaged ranges, and extracts the chosen members or all
into a new folder (`appcore::archives`; [GUI.md](GUI.md)).

## What is recognised

| Format | Variants | Checks | After damage |
|---|---|---|---|
| tar | v7, POSIX ustar, GNU (long names `L`/`K`, old sparse `S`, multi-volume `M`, labels `V`, dumpdirs `D`, base-256 numbers), POSIX pax (path, linkpath, size, mtime, uid/gid, uname/gname, global headers, GNU sparse 0.0/0.1/1.0, extended attributes and ACLs as notes) | header checksum (unsigned, or the signed sum of old tars) | a hole of known length inside a member's data damages only those bytes; a missing or bad header is skipped by searching forward byte by byte for the next valid header |
| cpio | old binary (both byte orders), odc, newc, crc | crc: the data checksum per file | the same search for the next header (magic, digits, name size, NUL) |
| zip | central directory (also ZIP64, prepended data such as a self-extractor stub), Info-ZIP Unicode path, extended timestamps, Unix modes and symlinks | CRC-32 per member, decoded size | without a readable central directory: scan for local headers; data descriptors (deflate: the stream end; stored: the descriptor whose size matches) |
| gzip | any number of members, FNAME/FEXTRA/FCOMMENT/FHCRC | CRC-32 and size per member | the member is decoded up to the damage; the input is searched for the next member header, accepted only if its deflate data decodes. If the 8 bytes before the new member are rescued, the damaged member's trailer gives the exact length lost, so a tar inside keeps its alignment |
| bzip2, xz, zstd | any number of streams (frames; zstd skippable frames are skipped) | the codec's own checks | the next stream or frame magic |
| LTFS | label and index (SNIA LTFS 2.x), percent-encoded names, symlinks, extended attributes as notes | | the newest index that parses; extents are mapped onto the tape files' blocks, unreadable blocks damage the bytes in them |
| MTF | Microsoft Tape Format 1.00a: NTBackup and Backup Exec tapes and `.bkf` files, every backup set, alternate data streams, sparse files, spanning over several media (see below) | descriptor block and stream header checksums, `CSUM` data checksums | a hole in a file's data damages only those bytes; a lost or bad block is skipped up to the next block whose header checksum is valid |

A compressed single file (`notes.txt.gz`) is one member, named from the
gzip header or the file name.

Not decoded, only listed: zip methods other than stored and deflate (for
example bzip2, LZMA, zstd, deflate64), shown as `unsupported`; encrypted zip
members (traditional, strong encryption, AES), shown as `encrypted`: they are
never decrypted and no password is ever tried. A zip inside a compression
layer is not read (decompress it first). bzip2 block-level resync (the block
magic is not byte-aligned) is not done: damage in a bzip2 stream loses the
rest of that stream. Before damage, bzip2 gives back every whole block
(up to 900 kB each); xz gives back output only in whole dictionary-sized
pieces (8 MiB at the default level), so damage in the first piece of an xz
stream loses all of it; zstd keeps back the last window of a damaged frame
(2 MiB at the default level, more at higher levels). After damage, two zero
blocks in a tar are not taken as its end if a valid header follows.

## What the results mean

- **intact**: every byte was read, and the checksum matches where the format
  has one (cpio crc, zip, gzip member).
- **damaged**: `damaged` lists the byte ranges of the file that are missing.
  A checksum mismatch without a known range (bytes changed rather than
  missing) is damaged too, with `checksum_ok: false`.
- **lost**: the member is known (its header, or the zip central directory, or
  the LTFS index) but no byte of its data could be read.
- **lost regions**: stretches of the archive skipped while searching for the
  next header after damage. Members whose headers were there are gone and
  cannot be listed by name.
- `resynced`: the first member found after such a stretch.

Deflate (gzip, zip) cannot resume in the middle of a stream: everything a
damaged stream would have produced after the damage is lost. With
multi-member gzip (pigz, bgzip, `gzip -c a b`), only the damaged member is
lost. For a single-member `.tar.gz` damaged in the middle, the tar members
before the damage are intact, the one it falls into is damaged to its end,
and the rest are lost (reported in the layer notes and as skipped input).

## Extraction

- Intact files are written; damaged ones only with `--include-damaged`, with
  missing bytes as zeros and `NAME.damage.json` next to them (status, byte
  ranges, checksum result, notes).
- Nothing is replaced without `--force` (and then only regular files and
  symlinks). A later copy of the same path in the archive (tar appends)
  replaces the copy this run wrote.
- Refused: absolute paths, paths with `..`, parents that are symlinks,
  symlinks whose target is absolute or resolves outside the output folder,
  device nodes, FIFOs and sockets. Hard links become hard links (or copies)
  of a member extracted earlier.
- Modes are applied without setuid, setgid and sticky bits; files stay
  owner-readable and writable. Modification times are set. Owners are not.
- Files are written to a temporary file in the output folder and renamed
  into place, so an interrupted run leaves no half-written file under the
  member's name.

## Limits against hostile input

| Option | Default | Stops |
|---|---|---|
| `--max-output BYTES` | 64 GiB | extraction once this much was written |
| `--max-decoded BYTES` | 1 TiB | decompression of a layer |
| `--max-ratio N` | 250 (after 256 MiB) | a layer whose output exceeds N times its input (a decompression bomb); 0 turns it off |
| `--max-members N` | 1 000 000 | the listing |

Zip members never decode past their recorded size. Names, pax headers,
sparse maps, the zip central directory and LTFS indexes have size caps; the
readers keep at most a few hundred KiB of the stream in memory. A limit stops
the read with `complete: false` and says which limit.

## Tapes and LTFS

`tape read` now records each file's block layout (`block_runs` in
`report.json`: `[length, count]`, length 0 for an unreadable block). With it,
every bad block becomes a hole of the right length at the right place. Older
reports have only the block-size histogram: a bad block is then assumed to
be the file's usual block length, exact when the file used one length.

For LTFS, give the folder of one partition. The index used is the newest
generation that parses among the tape files of the folder(s) (an index
with bad blocks usually does not parse; an older one is then used and the
notes say so), or `--index FILE`. Data on the other partition needs that
partition's folder (`--ltfs-other DIR`). Logical block numbers count
filemarks; they come from the report's positions (`READ POSITION`) or, if
missing, are counted from the start. When the report has no block layout and
the block lengths vary, the lengths are derived from the index extents and
checked against the bytes read.

## Acronis .tib file backups

A `.tib` file backup of Acronis True Image 2015 and later is read with all
its slices (found next to the file): members are `DRIVE/PATH`, the newest
version unless `--backup-version N`, every block checked against its MD5.
See [ACRONIS.md](ACRONIS.md).

## Microsoft Tape Format (NTBackup, Backup Exec)

MTF is the format of NTBackup (Windows NT 4 to Windows Server 2003; tapes
and `.bkf` files) and of Backup Exec (tapes and backup-to-disk `.bkf`
files). Windows Server Backup in Server 2008 and later writes VHD images
instead: not MTF. It is recognised by its header blocks (any known block
type with a valid header checksum), by the `.bkf` name, or with
`--format mtf`; `tape read` classifies a tape file as MTF and its summary
points here.

Inputs:

- a `.bkf` file (with its ddrescue mapfile, as above);
- a `tape read` folder: all its tape files are read in order as one
  medium, the bad blocks of `report.json` become holes;
- a single `file-NNNN.bin` of such a folder;
- a backup spanning several tapes or files: the first medium, then
  `--next PATH` for each further one, in order.

What is listed (`info`, `list`, and `report.mtf` in `--json`): every medium
(TAPE block: name, label, family and sequence number, software, date,
block size) and every backup set (number, name, description, type such as
normal or incremental, user, date, software and version, volumes, whether
it is encrypted, password-protected or compressed, the corrupt-file count
of its end block, and whether it was aborted). Members are named
`set-N/VOLUME/dir/file`, where `VOLUME` is the device name of the set's
volume block (`C:` becomes `C`). Files have their size, modification time
(converted with the set's recorded time zone; a set that records local
time has its times taken as UTC) and attributes (read-only, hidden, system, in use) in the
notes. Extraction sets the modification times of files.

Streams:

- standard data (`STAN`), also variable-length and continued streams;
  sparse files (`SPAR`) are written with the unbacked ranges as zeros;
- NTFS alternate data streams (`ADAT`) become separate members named
  `FILE:STREAM` (for example `b.bin:Zone.Identifier`), so they are
  extracted next to the file as sidecars;
- security descriptors (`NACL`), extended attributes, object IDs, reparse
  points, quota data, and the other metadata streams of section 6.2 are
  listed in the member's notes (kind and size) and not extracted;
- `CSUM` checksum streams are verified (`checksum_ok`);
- objects the backup program could not read (`CFIL` blocks, `CRPT`
  streams) are damaged from the stated offset, with the reason in the
  notes;
- unknown block types and stream IDs (vendor extensions, including Backup
  Exec's own) are skipped by their stated lengths and counted in
  `report.mtf` (`unknown_blocks`, `unknown_streams`), never interpreted.

Not supported:

- encrypted sets and streams, and EFS raw data (`NTED`): listed as
  `encrypted`, never decrypted; no password or key is used or tried;
- password-protected sets and media: listed as `unsupported`; the
  password is never read out or compared;
- software compression: frames whose compressed size equals the
  uncompressed size (stored) are read; frames compressed with Stac LZS221
  (the only algorithm the specification names, without documenting it)
  are listed as `unsupported`. Hardware (drive) compression is invisible
  to the reader and needs nothing;
- the media-based catalogs (`TSMP`, `TFDD`, `MAP2`, `FDD2` streams after
  each set) are noted, not used: the blocks themselves are read instead,
  which also works when a catalog is lost;
- MTF on optical media (Appendix E of the specification) and Backup Exec
  formats that are not MTF (its later disk-based storage) are not read.

After damage:

- a hole inside a file's data damages only those bytes;
- a descriptor block with a bad checksum, or a hole over one, is skipped
  up to the next valid block header (at the format's 512 or 1024-byte
  alignment); the skipped stretch is a lost region and the next file is
  `resynced`;
- files whose directory block was lost are placed under
  `set-N/VOLUME/_lost-dir-ID/` (the directory ID from the file block), so
  files of different directories are not mixed;
- files after a lost set header (SSET) go under `set-unknown-N/`; a lost
  TAPE block is noted.

Spanning: at the end of a medium the writer puts an end-of-tape block
(EOTM); the next medium starts with a TAPE block, then continuation copies
of the set, volume, directory and file blocks, and the rest of the
interrupted stream. With `--next`, the file is joined and is one member.
Without the next medium, the interrupted file is damaged from the end of
the medium, and the notes say that the backup continues. Media are taken
in the order given; the reader notes a continuation medium of another
media family.

## JSON

`--json` prints `{tool, version, command, image, map, report, extract}`.
`report` has `format` (`tar`, `tar.gz`, `cpio.xz`, `zip`, `gzip`, `ltfs`,
...), `variant`, `layer` (members, damaged members, skipped compressed
ranges, `suspect` decoded ranges whose CRC failed, notes), `members` (path,
kind, size, mode, uid/gid, mtime, link, status, damaged ranges, offset,
method, checksum_ok, encrypted, resynced, notes), `summary`, `lost_regions`,
`notes` and `complete`; for MTF also `mtf` (media and backup sets, as
above). `--progress jsonl` writes `{"type":"progress",...}`
lines and ends with one `{"type":"result","result":{...}}` line.

## Library

`drivesalvage-unpack` (crates/unpack) is toolkit-free: `read_path` /
`read(input, options, sink)` with a `Sink` (`NullSink` to list,
`extract::Extractor` to write, or the caller's own), `open_input` for an image
with its mapfile or tape bad blocks. The CLI's `unpack::unpack` and
`unpack::run_with` are the entry points for the desktop app.

## Testing

- Unit tests build every format in code, damage it (holes, flipped bytes,
  truncation, lost tape blocks) and check statuses, damaged ranges and the
  bytes read back; a deterministic fuzz loop runs truncated, bit-flipped and
  garbage input through every reader.
- `crates/unpack/tests/oracle.sh` makes archives with GNU tar, bsdtar, GNU
  cpio, Info-ZIP zip, gzip, bzip2, xz and zstd (black boxes), damages
  copies with matching mapfiles, and `tests/oracle.rs` (with
  `DS_UNPACK_FIXTURE`) compares every extracted file's SHA-256 with the
  original.
- No LTFS implementation was available as an oracle: LTFS is tested with
  volumes built to the specification.
- MTF is tested the same way: the unit tests write tapes and `.bkf` files
  to the specification (block and stream header checksums, dates, soft
  filemarks, spanning over two media, encrypted, compressed and sparse
  streams, hostile names) and damage them. The block IDs, header sizes
  and the date example of the specification are tests of their own. No MTF writer was
  available as an oracle; not yet run against tapes or `.bkf` files made
  by NTBackup or Backup Exec.
