# NTFS

drivesalvage reads NTFS volumes (Windows NT 3.1 format, the one every
Windows since XP writes) from a rescued disk image, read-only. It lists
every file with the clusters it occupies and whether those clusters were
rescued, copies files out byte for byte, and lists the deleted files whose
records NTFS still keeps. See [DISKFS.md](../DISKFS.md) for the commands; this
page says what the NTFS reader does and where its limits are.

## What is supported

- **Boot sector** at the start of the volume, or its **backup** in the
  volume's last sector when the first one was not rescued (found at the end
  of the image, or up to 64 MiB before it).
- **The MFT** (master file table), located from its own record; if that
  record is unreadable, from its copy in `$MFTMirr`. A fragmented MFT whose
  pieces are listed in extension records (an attribute list) is followed.
- **Every MFT record**, with its update-sequence check: a record whose
  sectors were not all written together (a *torn* write) is reported and its
  files are marked.
- **The folder tree is built from each record's own parent reference**, not
  from the folder indexes, so a damaged folder index loses no files.
- **File names**: the long (Win32/POSIX) name; the DOS 8.3 short name only
  when there is no other. Unicode names are kept as they are.
- **Hard links**: each name is listed (with a note `hard link 1 of 3`).
- **Alternate data streams** are listed as `file:stream` (for example
  `photo.jpg:Zone.Identifier`) and extracted like files.
- **Small files stored inside the MFT record** (resident data).
- **Sparse files**: holes read as zeros.
- **Compressed files** (the NTFS "compress contents" option, LZNT1): each
  compression unit is decompressed; a unit whose clusters were not rescued,
  or that does not decompress, is reported as damaged for exactly that
  16-cluster unit and zero-filled when extracted.
- **Files in attribute lists** (very fragmented files, files with many
  names or streams, whose attributes span several MFT records).
- **Symbolic links and junctions** (reparse points), and the Interix-style
  links ntfs-3g writes, are listed as links with their target; they are not
  extracted.
- **Volume label, serial number, NTFS version**, and in `details`: cluster,
  sector, MFT record and index record sizes, MFT location, records in use,
  and whether the boot sector came from the backup.

## Damaged volumes

What happens when parts of the volume were not rescued (the mapfile marks
them):

| What is unreadable | What you get |
|---|---|
| Boot sector | The backup boot sector is used (warning). |
| `$MFT`'s own record | Its copy in `$MFTMirr` is used (warning). |
| Both of those | The whole volume is scanned for MFT records; every file whose record is found is listed, marked *reconstructed*. |
| Some MFT records | Those files are named from their folder's index (name, size, time) and listed as *unknown*: their data cannot be located. Files in a folder whose own record is lost appear under `/$Orphans`. The rest of the volume is also scanned for copies of the lost records. |
| An extension record of the MFT | The part of the MFT it described is found by scanning the volume. |
| File data | The file is *damaged*; the exact byte ranges are listed and zero-filled when extracted with `--include-damaged`, with a `.damage.json` sidecar. |
| `$Bitmap` | Deleted files there are rated at best *partial*. |

A file whose parent folder cannot be found at all (its record was reused
or lost) is listed under `/$Orphans/`.

## Deleted files

When NTFS deletes a file it marks its MFT record as free and its clusters as
free in `$Bitmap`; the record keeps the name, the parent folder, the size,
the times and the list of clusters until a new file reuses it. drivesalvage
lists every such record (with `--deleted`), under its old path when the
parent folder still exists (or was deleted too and its record survives),
otherwise under `/$Orphans/`.

Each deleted file gets a rating:

- **good**: every cluster it used is still free and its record is
  complete (or its data was stored inside the record): the data is very
  likely intact.
- **partial**: some of its clusters have been given to other files since,
  its record is damaged, or `$Bitmap` could not be read for its clusters:
  part of the data may be wrong.
- **poor**: all of its clusters are in use again, or it has no cluster list:
  only the name and size remain.

Limits: a *free* cluster can still have been overwritten and freed again
later, so even *good* is a strong hint, not a guarantee; check recovered
photos and documents by opening them. Once an MFT record is reused by a new
file, the deleted file it described is gone from the MFT; deleted names
left in folder-index slack, `$LogFile` and `$UsnJrnl` are not read. For those
cases, carving by content (PhotoRec, see [SALVAGE.md](../SALVAGE.md)) is the
next step.

Which driver deleted the file matters. Windows and `ntfs-3g` leave the record
as described above. Linux's in-kernel `ntfs3` driver clears the
record's attributes when it frees it, so files deleted under `ntfs3` leave no
name, size or cluster list behind: `--deleted` lists nothing for them, and
`ntfsundelete` finds nothing either (seen on a real SSD, docs/HWTEST.md).
Only carving can bring their contents back.

## Not supported

- **Encrypted (EFS) files** are listed (note `encrypted (EFS)`) but not
  decrypted and not extracted: their bytes on disk are ciphertext.
- **Windows 10/11 "CompactOS"/WOF-compressed files** (XPRESS/LZX, used for
  system files by `compact /exe`) and **Data Deduplication** are listed as
  *unknown*. Cloud placeholders (OneDrive files not on the disk) list with a
  reparse-tag note and whatever data is present.
- Compressed files larger than 256 MiB (or more than 1 GiB of compressed
  files per volume) are listed as *unknown*: they are decompressed in
  memory.
- The `$LogFile` journal is not replayed: a volume that was not cleanly
  unmounted (reported as "marked dirty") shows the MFT as last written.
- When both boot sectors are lost the volume is not recognised.
- Volumes with more than 2^26 (67 million) MFT records are read up to that
  number.

## How it was tested

- `crates/diskfs/tests/ntfs_synth.rs` (runs everywhere): small volumes built
  field by field from the documentation: listing, extraction, a compression
  unit, deleted-file ratings, a lost record named from its index, the backup
  boot sector and `$MFTMirr`, an MFT in two fragments with a lost extension
  record, a full rebuild by scanning, EFS, and a 1500-round mutation fuzz
  (bit flips plus large values in size and count fields) that must not
  panic, hang or allocate without bound.
- `crates/diskfs/tests/ntfs_oracle.rs` (`cargo test -p drivesalvage-diskfs
  --test ntfs_oracle -- --ignored`; needs ntfs-3g, mkntfs, ntfsundelete,
  ntfscluster, setfattr and FUSE): volumes made by `mkntfs` with 512-byte,
  4 KiB and 64 KiB clusters and filled through an `ntfs-3g` mount of our own
  image file: 400 files, Unicode names, a 30-level tree, a fragmented file,
  sparse and compressed files, streams, hard links, a file with an attribute
  list, links, deleted files and a deleted folder. Every file extracts
  byte-identically; the deleted files match `ntfsundelete`'s list and come
  back byte-identical; damaged copies (boot sector, `$MFT` record, both
  copies, a range of MFT records, data clusters, a compression unit) give
  the results in the table above; 300 randomly corrupted copies do not
  crash the reader. Oracle: ntfs-3g 2022.10.3 (Ubuntu
  1:2022.10.3-5ubuntu1.1).
- Not yet tested against volumes written by Windows itself.

## Sources

Written from public documentation only: the Linux-NTFS project's "NTFS
Documentation" (Richard Russon, Yuval Fledel); Joachim Metz, "New
Technologies File System (NTFS)" (libyal format documentation); Brian
Carrier, *File System Forensic Analysis* (2005), chapters 11-13; Microsoft
Learn pages on the MFT, file record segments, attributes, multi-sector
headers, reparse point tags and file attributes; Microsoft [MS-XCA] section
2.5 for LZNT1. No NTFS implementation's source code was read; ntfs-3g and
ntfsprogs were used only as black boxes. See [PROVENANCE.md](../PROVENANCE.md).
