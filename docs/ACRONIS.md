<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Acronis True Image backups

drivesalvage reads Acronis True Image backups read-only, without Acronis
software: the disk and partition images of True Image 2020 and later
(`.tibx`) and the file backups of True Image 2015 and later (`.tib`).
Damaged or missing parts stay unreadable and are reported; nothing is
filled in with made-up data.

```sh
drivesalvage acronis info Backup.tibx                 # versions, disks, partitions, encryption
drivesalvage acronis verify Backup.tibx               # every page checksum and chunk SHA-1
drivesalvage disk files Backup.tibx                   # files of the newest version, rated
drivesalvage disk extract Backup.tibx --backup-version 3 --backup-part 2 -o out
drivesalvage acronis export Backup.tibx -o disk.img   # raw image + disk.img.map
drivesalvage acronis export Secret.tibx -o n.img --backup-part 2 --password-stdin < pw.txt
drivesalvage unpack list Files_full_b1_s1_v1.tib      # file backup: newest version
drivesalvage unpack extract Files_full_b1_s1_v1.tib --backup-version 1 -o out
```

## What is supported

| | `.tibx` (disk and partition backups) | `.tib` (file backups) |
|---|---|---|
| Versions | full, incremental (in the file), differential (`NAME-000N.tibx`); any version | full and incremental slices (`_full_b1_s1_v1.tib`, `_inc_b1_s2_v1.tib`); any version |
| Content | each disk (the stored partition table area plus every partition at its place) or one partition | every file, folder and junction, with dates |
| Split files | `NAME-0001.tibx` ... found next to the first; `--next FILE` for one elsewhere | volumes `_vN` found next to the first |
| Compression | Zstandard (Normal, High and Maximum all use it), stored | zlib / deflate |
| Encryption | AES-128, AES-192, AES-256 with **your** password | recognised, **not supported yet** (refused with a clear error) |
| Damage | page CRC-32C, chunk SHA-1, tree damage: the bytes of a bad chunk are bad ranges (a mapfile on export, damaged files in `disk`) | block MD5 and record CRC-32: a bad block is a damaged range of its file; a damaged listing falls back to scanning (files without names) |
| Commands | `acronis info/verify/export`, `disk parts/files/extract/info`, appcore | `acronis info`, `unpack info/list/extract`, appcore |

Not supported: `.tib` disk images (sector-based; True Image 2020 and later
no longer write them, and no sample was available), `.tib` of True Image
before 2015, encrypted `.tib`, AES-GCM `.tibx` (algorithm ids 5-7; none
seen), certificate-protected archives, Acronis Cyber Protect / Backup
server archives (archive3 variants other than True Image's), Mac backups,
the deduplicated Acronis Cloud format. Each is refused with a message that
says so rather than read wrongly.

## How a `.tibx` is read

- The archive is 4 KiB pages, each with a type and a CRC-32C. Several
  copies of the archive header exist; the newest whose trees read is used
  (an older one if the newest is damaged; `info` notes it).
- The header's trees list the versions, the disks and partitions of each
  version and their data streams, the data map (which chunk holds which
  stream bytes, per version) and the chunk map (where each chunk is, with
  its SHA-1).
- A version is assembled from its streams' extents written by it or an
  earlier version, the newest winning: an incremental or differential
  version reads through to the full one. The internal copies True Image
  makes for differentials are listed as `base_copy` and are not the
  default.
- The whole-disk view holds the stored disk start (MBR or GPT and its
  entries, 17 KiB) and every partition at its offset; space between
  partitions, the MSR partition (not backed up by True Image) and the backup
  GPT at the end read as zeros, as True Image would restore them. A
  partition-only backup (no partition table stored) opens as its first
  partition.
- `disk` reads every page of the chunks it uses once before listing (page
  checksums), so files touching a damaged or missing chunk are rated
  damaged. A chunk that fails only on decoding or its SHA-1 is found by
  `acronis verify` (and is a read error, never zeros, in `disk`).
- Encrypted archives: the password unwraps the archive's data key
  (PBKDF2-HMAC-SHA256 with the archive's salt and iteration count, about
  half a second); the key is confirmed on the encrypted name tree before
  anything is read. A wrong password is one clear error. There is no
  guessing, no word lists, no retry loop. Passwords never go on the command
  line: `--password-stdin`, `--key-file` (its bytes; one final newline is
  dropped) or the prompt.

## How a `.tib` file backup is read

- Each slice (version) is one or more files; its data ends with a pointer
  to its settings and its listing. The listing of a slice is the complete
  view of that version; unchanged files point back into earlier slices, so
  the earlier slices must be present to read them (a missing one is
  reported).
- Each file's index lists its blocks with their MD5; every block is
  decompressed and checked. Metadata records carry a CRC-32.
- Members in `unpack` are `DRIVE/PATH` (`N/Users/...`); junctions are
  listed as links and not followed.

## Damage

| What | `.tibx` | `.tib` |
|---|---|---|
| Flipped bytes in data | that chunk's bytes are bad (zeros + `-` in the export map; files touching them damaged) | that block of that file is damaged |
| Truncated file | chunks past the end are missing; the header copy at the start still opens it | blocks past the end missing; if the slice footer is gone, the slice is reported unreadable |
| Missing split or differential file | its chunks are missing; versions that do not use them read fully | a missing slice: later versions report it, files carried from it are unreadable |
| Damaged header copy | the next copy is used | the settings record fails its CRC: the slice is reported |
| Damaged tree page | the lost key range is reported, then every page of the archive is scanned for surviving leaves of that tree. Found chunk-map entries are used (each chunk is still checked against its SHA-1). Found data-map extents fill the lost range when the scan saw every leaf; otherwise only the chosen version's own extents are used, because an unseen newer extent could hide an older one. What stays unknown is a bad range | listing damaged: files found by scanning, without names |

## How the format was learned

Acronis publishes no specification. This reader was written clean-room
(see [CLEANROOM.md](CLEANROOM.md) and [PROVENANCE.md](PROVENANCE.md)):

1. **Prose notes, never code.** The `doc/` notes of
   github.com/prasadvagdargi/tibreader (`Format-Tibx.md`,
   `Format-Windows.md`, `Format-Sector.md`, `Files.md`) and two write-ups
   of github.com/TreadingTheTiber/acronis-tib-reader (`FORMAT_TIBX.md`,
   `legacy/ARCHIVE3_ENCRYPTION.md`) were read as prose and layout tables.
   The encryption write-up states that its author derived it from static
   decompilation of Acronis's `archive3.dll`; drivesalvage took from it
   only the record and chunk layouts and the key derivation it describes
   in prose (PBKDF2-HMAC-SHA256, AES-256-CBC key wrap, IV plus CBC
   ciphertext per chunk), and confirmed each on our AES-128/192/256 samples
   (they decrypt to the known disk) before use. No source file of any
   implementation, and no decompiled code, was opened.
2. **Our own samples.** Backups made with Acronis True Image 30.2.1.42980
   (trial, in a Windows 11 VM) of a generated 8 GB disk (GPT; NTFS, FAT32
   and exFAT partitions) whose every file is known by path, size and
   SHA-256, in each state of a scripted series of changes: defaults, a
   single partition, file backup, three compression levels, an incremental
   chain, a differential chain, 700 MB and 30 MB splitting, AES-128/192/256,
   and a `.tib` full + incremental chain and an encrypted `.tib`. The
   samples are private and never committed; the tests that use them run
   when `DS_ACRONIS_SAMPLES` names their folder and are skipped otherwise.
3. **Worked out on the samples** (not in any write-up): the page checksum
   byte order; the live-cell bitmap of tree leaves and that deleted cells
   carry no value; that the data map's u32 is the writing version and how
   versions (incremental and differential, with their base copies) combine;
   chunk index granularity (16 bytes) and chunk 0 as zeros; that the chunk
   SHA-1 covers the decoded data; the version record fields; the name
   records and the disk and partition descriptors; file placement of split
   and differential files; the encrypted layout of chunks and the name
   tree; for `.tib`, the global offsets across slices, the record CRC-32,
   the listing entry layout and that each slice lists its whole version.
4. **Verification**: every file of every version of every sample is read
   through drivesalvage's own NTFS, FAT32 and exFAT readers (or the `.tib`
   reader) and compared by SHA-256 with the manifest of that data state;
   synthetic backups (written by the tests) cover the damage cases and
   hostile inputs.

Open points: encrypted `.tib` framing (one sample; layout not confirmed),
the compression level (not visible in the format), sector-based `.tib`.
