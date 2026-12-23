<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Android dumps, images and backups (`android`)

`drivesalvage android` reads what you get off an Android phone or tablet:
whole-device dumps (eMMC/UFS read out with a chip reader, an ISP tap or a
recovery `dd`), single partition images, the sparse images and `super`
images from factory firmware packages, boot images, vbmeta images and
`adb backup` files. Everything is read-only: the input is never written,
patched or re-signed, and **nothing is decrypted**: FDE, FBE, metadata
encryption and encrypted backups are recognised and reported, never
opened. drivesalvage does not ask for or try any key or password.

Library: `crates/android` (formats), `crates/diskfs` (`erofs`, `f2fs`,
and the existing `ext` reader), CLI: `crates/cli/src/android.rs`.

## Commands

```
drivesalvage android info     <IMAGE> [--partition NAME] [--slot N] [--json]
drivesalvage android files    <IMAGE> [--partition NAME] [--json]
drivesalvage android extract  <IMAGE> -o DIR [--partition NAME] [--path P] [--include-damaged] [--force]
drivesalvage android unsparse <SPARSE> -o RAW [--force]
drivesalvage android dump     <IMAGE> --partition NAME -o RAW [--force]
drivesalvage android boot     <IMAGE> [--partition NAME] [-o DIR] [--force]
drivesalvage android vbmeta   <IMAGE> [--partition NAME] [--check DIR]
drivesalvage android backup   <FILE.ab> [-o DIR] [--force]
```

Every command takes `--json`; the long ones (`extract`, `unsparse`,
`dump`) take `--progress text|jsonl|none` (jsonl as in
[PROGRESS.md](PROGRESS.md)) and stop cleanly on Ctrl-C. Outputs are created
new; an existing file is only replaced with `--force`, and an output that
is the input itself is refused. A block device is accepted as IMAGE only
with `--allow-device-source`, and is opened read-only. A GNU ddrescue
mapfile next to a raw dump (`IMAGE.map`, or `--map`) marks unread areas:
files in them are DAMAGED, as with `disk files`.

`--partition` takes a GPT partition name or number, or a logical partition
in `super` (`system_a`, `vendor_b`, ...). The layers stack: a logical
partition inside the `super` partition of a GPT dump that is itself a sparse
image opens directly, without unpacking anything to disk.

Exit codes: 0 done, 1 failure or refusal (also: a vbmeta check mismatch,
files not written), 2 usage error.

## What is read

| Format | Read | Not (yet) read |
|---|---|---|
| GPT with Android names | Partition role (boot, vendor_boot, init_boot, dtbo, vbmeta, super, system/vendor/product/odm, userdata, metadata, misc, persist, modem/radio, Qualcomm `xbl`/`abl`/`tz`/`rpm`/`aop`/`devcfg`/`hyp`/`keymaster`/`fsg`/`modemst1/2`, MediaTek `preloader`/`lk`/`nvram`/`nvdata`/`proinfo`/`protect1/2`/`seccfg`/`md1img`/`scp`/`sspm`/`tee`/`spmfw`, ...), A/B pairs (`_a`/`_b`) and unpaired slot partitions | Pre-GPT layouts (MediaTek scatter-only `EBR`/`PMT` tables, Qualcomm MBR/EBR chains are read as MBR) |
| Sparse images | Header, raw/fill/don't-care/CRC32 chunks; read in place (binary search); `unsparse` keeps don't-care as holes and checks the CRC32 chunks and the image checksum | |
| Dynamic partitions (`super`, LP metadata) | Geometry and its backup, primary and backup metadata per slot (SHA-256 checked), partitions, groups, block devices, linear and zero extents; logical partitions are read through their extents | Multi-device super (extents on another block device are listed and read as unknown); retrofit (`super` split across `system_a/b`) |
| Boot images | `boot` v0-v4, `vendor_boot` v3/v4 (vendor ramdisk table with types, bootconfig), `init_boot`; kernel version string, kernel format (gzip/LZ4/arm64 Image/zImage), MediaTek 512-byte section header; ramdisk compression and cpio listing (newc, concatenated archives); DTB list (concatenated FDTs, DTBO table): model and compatible | Ramdisks in XZ/LZMA/Zstandard/bzip2 (recognised, not unpacked); Samsung/LG/Sony vendor boot formats; signature blocks after the image |
| AVB (vbmeta) | vbmeta images and AVB footers: algorithm, rollback index, flags, release string, descriptors (property, hashtree, hash, kernel cmdline, chain partition); the vbmeta digest (`hash_ok`); `--check DIR` hashes `DIR/<partition>.img` against hash and hashtree descriptors (rebuilds the dm-verity tree) | Signature verification against a public key (the public key is shown as its SHA-256 hash only); FEC data |
| ext4 | All of [diskfs/ext.md](diskfs/ext.md); Android-made ext4 (no journal, `metadata_csum`, `encrypt`, `casefold`, `project`, `quota`, `verity`) checked against `mke2fs -d`; folders encrypted with FBE are listed in place with entries as `#inode` | `shared_blocks` images made by `e2fsdroid` were not available as an oracle |
| F2FS | Superblock (two copies), checkpoint pack choice (version + CRC, torn packs refused), NAT with the version bitmap and the NAT journal, inodes (extra attributes, flexible inline xattr), inline data and inline dentries, dentry blocks, direct/indirect/double-indirect node trees; FBE names as `#inode`, contents unknown | Compressed files (listed as unknown), deleted-file recovery, multi-device |
| EROFS | Superblock (with CRC32C), compact and extended inodes, flat/inline/chunk-based files, directories, symlinks; compressed files: LZ4 (incl. big physical clusters and the 0-padding layout), MicroLZMA, DEFLATE; full and compact indexes; decompressed when extracted | Fragments, ztailpacking, interlaced pclusters, Zstandard, extra devices (reported) |
| userdata encryption | FDE crypto footer (version, cipher) in the last 16 KiB; FBE from the file system feature flag and the per-file encryption flags (count of encrypted files and folders); unrecognised high-entropy partitions reported as metadata encryption or FDE with a separate footer | Decryption, of any kind, ever |
| `adb backup` (.ab) | Header, version, zlib stream, tar (ustar, GNU long names, pax); app list; extraction with path traversal refused | Encrypted backups: recognised and refused |

## How it was tested

Unit tests with generated images for every parser, plus fuzz-style tests
(every truncation length and bit flips of a valid image) that must never
panic. Black-box oracles (generated data only, no device firmware):

- `crates/diskfs/tests/android-oracle.sh` + `android_oracle.rs`: nine
  `mkfs.erofs` variants (plain, chunked, lz4, lz4hc, lz4hc with 64 KiB
  pclusters, legacy lz4 layout, lzma, deflate, 1 KiB blocks), F2FS from
  `sload.f2fs` and two kernel-written F2FS images
  (`DS_ORACLE_KERNEL=1`, loop mount, the second with extra attributes,
  inode checksums, flexible inline xattrs and crtime): every one of the
  319 files matches the source tree byte for byte. (sload.f2fs 1.16 with
  those extra features wrote one wrong byte into a large file, which the
  kernel read back the same way; so that image is made by the kernel.)
- `crates/android/tests/oracle.sh BINARY OUTDIR`: `img2simg` sparse images
  (4 KiB and 1 KiB blocks) of Android-style ext4 system and userdata images
  unsparse byte-identical to the raw images and to `simg2img`'s output, and
  their files extract from the sparse image unchanged; `mkbootimg` boot
  images v0-v4 and vendor_boot v3/v4 unpack to the same kernel, ramdisk,
  DTB, bootconfig and command lines as went in (and as `unpack_bootimg`
  reports); with `DS_ORACLE_KERNEL=1`, ext4 and F2FS images with an
  fscrypt folder made by the kernel (a v2 policy and a generated test key,
  `fscrypt-test-key.py`) report FBE with 5 encrypted entries and extract
  only the plain file.
- On a real USB SSD partition (block device, `--allow-device-source`): a GPT
  dump with boot_a/boot_b, an EROFS system_a, an F2FS vendor_a and an
  F2FS+FBE userdata written to it, then read back: every file matches, the
  boot_b dump equals the boot image; a sparse image written to the device
  unsparses to the raw image.

Not available as oracles on the test machine: `lpmake`/`lpunpack`/`lpdump`
(LP metadata) and `avbtool` (vbmeta) are not packaged for Ubuntu; the LP and
AVB readers are tested only against images generated from the public
documentation, and the layouts were not confirmed against the reference
tools.

## Limits worth knowing

- Encrypted data stays encrypted. With FBE, the folders created before the
  first unlock (and everything outside the encrypted folders) are readable;
  the files of apps and the user under `/data/data`, `/data/media` are not.
  With metadata encryption (Android 11+) the whole userdata looks random
  and no file system is found; drivesalvage says so and stops.
- A dump read with read errors: give the ddrescue mapfile; damaged ranges
  are tracked through every layer (sparse, GPT, LP extents).
- Signatures are reported, never verified against keys and never removed;
  drivesalvage does not produce images for flashing.
