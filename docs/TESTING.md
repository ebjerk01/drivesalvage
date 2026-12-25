<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Tests that need a tool, a fixture or a live drive

`scripts/check.sh` (the CI gate) runs `cargo test --workspace`. Some tests
compare our readers and writers with other programs used as black-box
oracles, or need a fixture image or a live virtual drive. When that is
missing they print a line with "skipped" and **pass without checking
anything** (or check only the part that needs nothing). A few more are
`#[ignore]` and run only with `cargo test -- --ignored`.

So that a green run is not read as more than it is, `check.sh` runs the
tests with `--show-output` and ends the test step with a summary from
`scripts/test-skips.sh`: how many tests passed, how many are ignored, and
which passing tests skipped checks, with the line each printed. On GitHub
Actions the count is also a notice on the run. CI installs xorriso, GNU
ddrescue, qemu-img and the fonts; every other row below is skipped there
unless the runner image happens to have the tool.

## Tools

| Tool (Debian package) | Suites |
|---|---|
| xorriso | `discfs` interop, interop_sessions, hfs |
| genisoimage | `discfs` interop, hfs |
| hfsutils, hfsprogs (`mkfs.hfsplus`) | `discfs` hfs; `diskfs` hfs_apm, hfs_fuzz |
| e2fsprogs (`mke2fs`, `debugfs`) | `diskfs` ext_oracle, ext_fuzz, reformatted_search |
| btrfs-progs | `diskfs` btrfs_oracle, btrfs_fuzz, reformatted_search |
| xfsprogs | `diskfs` xfs_oracle, xfs_fuzz, reformatted_search |
| apfsprogs (`mkapfs`), libfsapfs-utils (`fsapfsinfo`) | `diskfs` apfs_synth |
| gddrescue | `image` interop; `drivesalvage` image_run |
| qemu-utils (`qemu-img`), 7zip (`7z`), ewf-tools (`ewfacquire`) | `formats` oracle_tests |
| libcdio-utils (`cd-info`), cdrdao, genisoimage (`isoinfo`) | `formats` interop |
| testdisk (`photorec`) | `salvage` photorec_zeros |
| ffmpeg (`ffmpeg`, `ffprobe`) | `dv` e2e (oracle checks only) |
| python3 | `loader` sample_driver |
| dbus-daemon | `notify` desktop notification |
| fonts-inter, fonts-jetbrains-mono | `drivesalvage-gui` layout (each font's leg) |

The `fbackup` permission tests skip when run as root, where file
permissions are not enforced.

## Environment variables

| Variable | Suites | Made by |
|---|---|---|
| `DS_VHBA_LIVE=1` | `vhba` live; `drivesalvage` vdrive_os and the multi-session mount | vhba loaded, [VTEST.md](VTEST.md) |
| `DS_VHBA_LIVE=1 DS_HELPER_LIVE=1` | `helper` live | [HELPER.md](HELPER.md) |
| `DS_EXT_KERNEL_FIXTURE`, `DS_BTRFS_KERNEL_FIXTURE`, `DS_XFS_KERNEL_FIXTURE`, `DS_HFS_KERNEL_FIXTURE` | `diskfs` *_kernel | `crates/diskfs/tests/*-kernel-fixture.sh` |
| `DS_ANDROID_ORACLE` | `diskfs` android_oracle | `crates/diskfs/tests/android-oracle.sh` |
| `DS_ZFS_FIXTURE` | `zfs` oracle | `crates/zfs/tests/zfs-fixture.sh` |
| `DS_FLUX_FIXTURE`, `DS_FLUX_GW` | `flux` oracle | `crates/flux/tests/oracle.sh` |
| `DS_UNPACK_FIXTURE` | `unpack` oracle | `crates/unpack/tests/oracle.sh` |
| `DS_LUKS_FIXTURE`, `DS_VERA_FIXTURE`, `DS_BITLK_FIXTURE` | `unlock` luks_oracle, vera_oracle, bitlk_oracle | `crates/unlock/tests/*-oracle-fixture.sh`, [ENCRYPTED.md](ENCRYPTED.md) |
| `DS_ACRONIS_SAMPLES` | `acronis` sample_* (real True Image backups, private: never committed) | backups made with Acronis True Image, [ACRONIS.md](ACRONIS.md) |
| `DS_GUI_E2E_*` | `drivesalvage-gui` disk_e2e, ecc_e2e, fbackup_e2e, vdrive | `scripts/vtest/guitest.sh` |
| `DS_GUI_HW_DISK` | `drivesalvage-gui` hw_disk | [HWTEST.md](HWTEST.md) |

## Ignored tests

Run with `cargo test -p CRATE -- --ignored`: the `discfs` and `master`
interoperability tests that need several tools at once, the NTFS oracle
(ntfs-3g), and fixture writers for oracles run by hand (`formats`:
`DS_ORACLE_DIR`, `DS_CDI_ORACLE`; `audio` FLAC: `FLACDEV_OUT`,
`FLACDEV_IN`).
