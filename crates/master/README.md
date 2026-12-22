<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# drivesalvage-master

Offline optical image mastering for drivesalvage (M10): build an image file of
2048-byte sectors from a directory or from a tree assembled in code. ISO 9660
(levels 1-3) with Joliet and Rock Ridge, UDF 1.02 / 2.01 / 2.50 / 2.60 alone or as
a bridge with ISO 9660, El Torito boot catalogs and hybrid MBR / GPT images.
Native Rust, std plus `serde` (for the JSON summary); no external tools.

**Image files only.** Nothing here writes to a disc or a device; burning is
the separate, opt-in `burn` crate under `Effect::WriteMedium`.

CLI:

```
drivesalvage master <DIR> (-o <IMAGE.iso|IMAGE.cue> | --dry-run) [--iso-level 1|2|3]
    [--joliet] [--rock-ridge] [--udf 1.02|2.01|2.50|2.60] [--bridge] [--volid ID]
    [--date RFC3339 | --source-date-epoch] [--boot-bios IMG] [--boot-efi IMG]
    [--hybrid mbr|gpt] [--cue] [--force] [--json] [MASTER OPTIONS]
```

`--udf X` alone makes a UDF-only image; `--bridge` adds ISO 9660 (UDF 1.02 when
`--udf` is not given). `--dry-run` prints the layout and the exact size.

## Library

```rust,no_run
use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree, UdfRevision};
let scan = Tree::from_dir("dir".as_ref(), &ScanOptions::default())?;
let mut o = Options::new(Time::parse("2024-01-01T00:00:00Z").unwrap());
o.rock_ridge = true;
o.joliet = true;
o.udf = Some(UdfRevision::V250);
let p = plan(&scan.tree, &o)?;          // layout, exact size, warnings: no data read
println!("{} bytes", p.size_bytes());
p.write_iso("out.iso".as_ref(), false, &mut |_progress| {})?;
# Ok::<(), drivesalvage_master::MasterError>(())
```

- **Input:** `Tree` of directories, files, symbolic links and special files
  (FIFOs, sockets, devices: Rock Ridge and UDF only). A file's bytes come from a
  path (opened read-only while writing; a size change since the scan fails the
  write), from memory, or from a sparse description (`Sparse`: length plus data
  runs, the rest zero), so multi-GiB test files need no memory. `Tree::from_dir`
  reads a directory without following symbolic links (records them) unless
  asked; it groups hard links, can leave out hidden names, special files and
  files above a size, and reports what it skipped.
- **Plan:** `plan` lays out the whole image without reading file data: every
  area with its sectors, the exact size, counts, renamed names, relocated
  directories, boot entries and warnings (`Summary`, serialisable).
- **Output:** `write_to` (any `Write`), `write_iso`, `write_cue` (BIN/CUE,
  Mode 1/2352, sectors built by `drivesalvage-cdsector`). File data is streamed
  from the sources in order; the metadata is small and kept in memory.
  `ImageReader` gives `Read + Seek` over the image without writing it (the tests
  read 9 GiB images this way). Progress callback with done/total bytes.
- **Output safety:** outputs go to a temporary file renamed at the end
  (`drivesalvage-formats` `fsio`); an existing output only with `force`; never
  an input file, never inside the scanned tree (followed symbolic link targets
  included).

## Formats and standards

| Part | What is written | Standard |
|---|---|---|
| ISO 9660 | PVD, terminator, L and M path tables, directory records (never across a sector), levels 1 (8.3, upper case d-characters), 2 (30 characters) and 3 (files of 4 GiB and more as multi-extent records of 4 GiB - 2 KiB sections); colliding mangled names get numeric suffixes; deeper than 8 levels kept as is with a warning (relocated with Rock Ridge) | ECMA-119 4th ed. 6.8, 7.4-7.6, 8.4, 8.5, 9.1, 9.4, 10 |
| Joliet | SVD with escape `%/E` (UCS-2 level 3), names up to 64 UTF-16 units (shortened, extension kept, `~n` on collision), `* / : ; ? \` replaced | Joliet specification (Microsoft, 1995) |
| Rock Ridge | SUSP SP, CE (continuation areas in their own blocks), ER `IEEE_P1282`; RRIP 1.12 PX (with inode serial), PN, SL (long targets over several SL entries), NM (any length), TF (modify, access, attributes), CL / PL / RE for directories deeper than 8 levels (moved into a hidden `rr_moved`) | IEEE P1281 (SUSP 1.12), IEEE P1282 (RRIP 1.12) |
| UDF | Volume recognition (BEA01 / NSR02 or NSR03 / TEA01), main and reserve volume descriptor sequences (PVD, IUVD, PD, LVD, USD, TD), LVID (closed, with file/directory counts and revisions), AVDP at 256, N-256 and N, read-only partition at 257, FSD, file entries (1.02 / 2.01) or extended file entries (2.50 / 2.60), FIDs, CS0 (8- or 16-bit OSTA compressed Unicode, 255-byte names), symbolic links as path components, device nodes, small files embedded in their entry (UDF-only images), unique IDs; 2.50 / 2.60: metadata partition map with metadata file, mirror file and a separate mirror copy | ECMA-167 3rd ed. parts 2-4; OSTA UDF 1.02, 2.01, 2.50, 2.60 |
| Bridge | ISO 9660 and UDF in one image, sharing every file's data extent | ECMA-167 part 2 (volume recognition next to ECMA-119); OSTA UDF bridge format |
| El Torito | Boot record VD at 17, catalog (validation entry, default entry, section headers 90h/91h, platform 0 BIOS and EFh UEFI, no emulation, up to 30 entries); optional boot information table patched into BIOS images as they are written (load size default 4 x 512 bytes; EFI images: whole image in 512-byte units, 0 above 65535 so firmware reads the whole file) | El Torito 1.0 (Phoenix/IBM, 1995); mkisofs(8) `-boot-info-table` description |
| Hybrid MBR | Partition 1 type 17h over the whole image (active when a BIOS entry exists), partition 2 type EFh over the UEFI image; optional 440 bytes of user boot code; image padded to 1 MiB | MBR layout, isohybrid(1) documented conventions |
| Hybrid GPT | Protective MBR (EEh), GPT header + 128 entries at LBA 1-33 and backup at the end, one EFI System Partition over the UEFI image; image padded to 1 MiB; the UDF anchor at N is left out (the backup GPT is there; 256 and N-256 remain) | UEFI 2.10 5.2.3, 5.3 |

Module headers cite the clauses each part implements.

## What is not generated

- **No boot loaders.** No isolinux, GRUB, shim or MBR code is shipped. You supply
  the BIOS no-emulation image, the UEFI image (a FAT image holding
  `EFI/BOOT/BOOTX64.EFI`) and, for `--hybrid`, the MBR code (e.g. from your
  syslinux / GRUB installation). Without MBR code a hybrid image boots on UEFI
  only from USB; BIOS USB boot needs the code.
- No floppy / hard-disk emulation, no ISO 9660:1999 (level 4), no CD-ROM XA, no
  HFS / Apple partition map, no zisofs, no multisession or appendable images, no
  UDF write-once structures (VAT, sparing tables), no ACLs or extended
  attributes, no Joliet symbolic links (Joliet and plain ISO 9660 views leave
  symbolic links and special files out, with a warning).

## Limits

- ISO 9660 levels 1 and 2: files up to 4 GiB - 1 byte (one record). Level 3:
  any size, in 4 GiB - 2 KiB sections. Larger files at levels 1/2 fail, or with
  `--oversize skip|udf-only` are left out or recorded in UDF only.
- UDF: files up to 114 extents of 1 GiB - 2 KiB (one entry block of allocation
  descriptors, about 114 GiB).
- The image: at most 2^32 sectors (8 TiB); BIN/CUE: at most the CD address range.
- At most 65535 directories in ISO 9660 path tables; at most 1000 levels.

## Reproducibility

The same `Tree` and `Options` give the same bytes, every time and on every
machine. The library never reads the clock, the environment or random numbers:
names are sorted (byte order), nodes are numbered in tree order, and the UDF
volume set identifier, the disk signature and the GPT GUIDs are derived from the
volume time, the volume identifier and the image size. The CLI scans a
directory in sorted order; for a reproducible image from a directory:

- `--date T` sets every recorded time to `T` (and the volume time);
- `--source-date-epoch` clamps times to `SOURCE_DATE_EPOCH` (reproducible-builds
  semantics) and uses it as the volume time;
- `--normalize-ownership` records owner and group 0 and plain permissions
  (Rock Ridge PX and UDF permissions otherwise carry the scanner's ids and modes).

Without `--date` / `--source-date-epoch` the volume time is the current time and
file times come from the files. Tests check that two runs give identical bytes,
from memory and from disk, and that insertion order does not matter.

## Verification

`cargo test -p drivesalvage-master` reads every test image back with
`drivesalvage-discfs` and compares it, view by view (Rock Ridge, Joliet, UDF),
with the tree: names, kinds, sizes, contents (whole files, or windows around
every section boundary and data run for multi-GiB sparse files), symbolic link
targets, times and modes, plus a reader that must report no issue and a bridge
cross-check with no mismatch. Covered: every ISO level and UDF revision, bridges,
the metadata mirror standing in for a lost metadata area, Rock Ridge relocation,
255-byte and Unicode names, 60 random trees (deep nesting, collisions, empty
files), files of exactly 4 GiB - 1 byte and of 9 GiB, El Torito catalogs and
boot information tables byte by byte, MBR and GPT (CRCs checked), BIN/CUE
through `drivesalvage-formats` (every sector EDC/ECC-verified), output refusals
and determinism.

`cargo test -p drivesalvage-master --test interop -- --ignored --nocapture`
runs the installed independent tools: `isoinfo -d / -f -R / -f -J / -l`,
`xorriso -find / -extract / -report_el_torito / -report_system_area /
-check_media`, `7z l / x`, `udfinfo` (udftools), `fdisk -l`, `sfdisk -d /
--verify`, `file`. Results with xorriso 1.5.6, 7-Zip 26.00, udftools 2.3,
genisoimage's isoinfo, util-linux fdisk/sfdisk: every listing complete,
every extracted file identical. Known quirks of those tools (not of the images):

- 7-Zip's UDF reader does not open a volume that holds a UDF symbolic link, and
  flags UDF 2.50 / 2.60 volumes (metadata partition) with "Headers Error" while
  listing and extracting them completely (it does not open mkudffs's 2.50 images
  at all). For bridge images it reads the ISO 9660 / Joliet side.
- `sfdisk --verify` reports the isohybrid-style MBR (partition 1 over the whole
  image, overlapping the EFI partition) as an overlap; that layout is intended.
- `isoinfo -l` shows Rock Ridge owner/group differently from `xorriso -lsl`
  (also for genisoimage's own images).

Found in `drivesalvage-discfs` while testing (worked around in the tests, not
changed here): its Rock Ridge SL parser does not join a component continued
over two component records (single components over 250 bytes), and its bridge
cross-check matches paths case-insensitively, so files whose names differ only in
case are paired wrongly.

## Provenance

Original code written from the public standards above; no code from libisofs /
xorriso, genisoimage / mkisofs, mkudffs, the Linux kernel or other
implementations was read or copied. Independent tools are only run as black-box
readers in the ignored interop tests.
