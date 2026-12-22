<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# vtest: end-to-end tests on virtual drives

`scripts/vtest/` starts a drivesalvage virtual optical drive (vhba) for an
image, optionally replaying captured damage, waits until the kernel has made
`/dev/srN` and `/dev/sgN`, runs a command against it, and removes the drive.
Optical reads, audio ripping, burning (once the writable recorder lands in
`crates/vdrive`) and the UI can all be tested through the real kernel SCSI
path without touching a real drive.
The hardware test kits for real drives (docs/HWTEST.md) use the same library
in their mock mode (`scripts/hwtest/mock.sh`).

Every device it makes has INQUIRY vendor **`DSTEST`**. On the test machine a
udev rule (`/etc/udev/rules.d/99-drivesalvage-test.rules`) keeps such devices
from being automounted on the desktop. Find devices by the variables vtest
sets, never by guessing node names: `/dev/sr0` there is a real drive.

## Requirements

The vhba module loaded and `/dev/vhba_ctl` writable by you (see
[VDRIVE.md](VDRIVE.md#requirements)), a built `drivesalvage` (set
`DRIVESALVAGE=/path/to/drivesalvage`, else the one on `PATH`), `python3` (to
read the ready JSON), and for data views `fusermount3`.

## One command

```sh
scripts/vtest/vtest IMAGE [--replay STORE|MAP] [--media cd|cdr|dvd|bd] [--sample S] -- COMMAND ARGS...
```

`{sr}`, `{sg}` and `{addr}` in the arguments are replaced by the block node,
the SCSI generic node and the `H:C:I:L` address; the same values are in
`VTEST_SR`, `VTEST_SG`, `VTEST_ADDR`, and the full ready JSON is in the file
`VTEST_INFO`. The exit status is the command's (125 when the drive could not be
started, with the reason on stderr).

```sh
# Recovery against replayed damage:
scripts/vtest/vtest disc.cue --replay captured.dsm -- \
    drivesalvage optical read {sg} --project out.dsr --passes 3
# Audio ripping:
scripts/vtest/vtest audio.cue -- cdparanoia -d {sr} -B
# A shell for several steps:
scripts/vtest/vtest disc.iso -- sh -c 'blkid $VTEST_SR && sg_inq $VTEST_SG'
# A data view instead of a drive (FUSE, no vhba); {file} is the user-data file:
scripts/vtest/vtest --data disc.ccd -- ddrescue -b 2048 {file} out.iso out.map
```

## Several steps or drives (bash)

```sh
. scripts/vtest/lib.sh
vtest_start disc.cue --replay damage.map || exit 1
A_SG=$VTEST_SG A_PID=$VTEST_PID
vtest_start other.iso || exit 1          # a second drive
drivesalvage optical read "$A_SG" --store a.dsm
drivesalvage optical read "$VTEST_SG" --store b.dsm
vtest_stop                               # the second
vtest_stop_pid "$A_PID"                  # the first
```

`vtest_data_start IMAGE [--track N] [--replay ...]` / `vtest_data_stop` do the
same for data views (`VTEST_FILE`).

## From Rust tests

`drivesalvage_vhba::harness` (a dependency of the CLI crate) starts a `DSTEST`
drive in process; the test is skipped unless `DS_VHBA_LIVE=1`:

```rust
let Some(d) = drivesalvage_vhba::harness::live_drive(&cue, Some(&map)).unwrap() else {
    return; // live tests are off
};
let sg = d.nodes.generic.clone().unwrap();
let mut dev = drivesalvage::optical::open_device(&sg, 30).unwrap();
// ... the code under test against `dev` ...
// dropping `d` removes the drive
```

Run live tests on the test machine with, for example,
`DS_VHBA_LIVE=1 cargo test -p drivesalvage-vhba -- --test-threads=1`.
The crate's own live tests (`crates/vhba/tests/live.rs`) and the CLI's
`vdrive_os::live` test are examples; the latter checks that `optical identify`
and `optical read --project` give the same report, unrecovered ranges, resolved
mapfile and image through the kernel as against the in-process drive.

Without vhba, `drivesalvage_vdrive::in_process` runs the same engine behind the
transport mock: faster, and enough for most unit tests.

## Burning

`vtest --recorder MEDIA --save BASE -- COMMAND` gives COMMAND a blank
writable recorder instead of an image (see
[VDRIVE.md](VDRIVE.md#writable-recorders)). The burned disc is in
`BASE.json`/`.iso`/`.cue`/`.bin` after the drive is removed.
`scripts/vtest/burntest.sh [WORKDIR]` burns with `drivesalvage burn`, wodim,
cdrdao, growisofs and xorriso and checks every result. See
[BURN.md](BURN.md#through-the-kernel-with-other-burners-as-oracles).
`scripts/vtest/ui-burntest.sh TARGET_DIR [WORKDIR] [SHOTS_DIR]` does the
same from the desktop app's Burn page on a private headless Weston (dry run,
confirmed burn with verify, Cancel, Writing off) and backs up a two-session
CD-R on its Disc backup page; see [UI.md](UI.md#for-developers-and-testers).
`DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/archivetest.sh [WORKDIR]`
feeds a box of discs to `archive run` on one DSTEST drive (a new disc is
loaded each time the tray opens) and checks the library, the retry list,
stop and resume, rebuild and the exports; see
[ARCHIVE.md](ARCHIVE.md#testing-without-a-drive).
`scripts/vtest/archivemulti.sh [WORKDIR]` does it on three DSTEST drives at
once, each fed its own queue: the same disc in two drives (read once), a
damaged disc, a DVD reporting CSS (refused with `--protection skip`), a
drive that goes away mid-batch (it needs attention, the others go on), a
preset, and `--max-discs` across two drives; it checks the catalogue, the
batch report and the `batch_ended` line.
`scripts/vtest/servicetest.sh [WORKDIR]` runs the background service
([SERVICE.md](SERVICE.md)) as a plain process on two DSTEST drives: discs
inserted while it runs start a batch, `stop_drive` stops one drive while
the other goes on, `stop` in the middle of a disc, and a job started through
the API survives a restart of the service; with `SERVICETEST_SHOTS=DIR` and
`DRIVESALVAGE_UI` it also takes screenshots of the Disc library page as the
service's client. It never enables a systemd unit.

```sh
scripts/vtest/vtest --recorder cd-r --save /tmp/out -- \
    sh -c 'drivesalvage burn {sr} disc.iso --write --confirm "$(drivesalvage burn {sr} --info --json |
        python3 -c "import json,sys; print(json.load(sys.stdin)[\"identity\"])")"'
```

## Self test

```sh
DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/selftest.sh [WORKDIR]
```

Builds an ISO (xorriso), its BIN/CUE, an audio CUE and a damage map, then
checks: `dd`, `blkid`, `sg_inq`, `xorriso -indev`, `optical identify`, a
`sudo mount -o ro` with file comparison, EIO on the replayed bad sectors,
`ddrescue -d` mapping exactly the bad sectors, `optical read --project`
reporting them, `cdparanoia -Q` and a bit-exact rip of an audio track, and a
data view equal to the ISO. Checks whose tool (or `sudo -n`) is missing are
skipped. Result on the developers' test PC (Ubuntu 26.04), 2026-12-22: 14 passed.

## Good to know

- The kernel and udev read a new disc by themselves (the first and last
  sectors, for file system probing). With `--sample rotate` those reads use
  up captured samples; put the damage you test away from the start and end of
  the disc, or use `--sample N`.
- Through the page cache the kernel fails whole folios (up to 64 KiB) around a
  bad sector; use direct I/O (`dd iflag=direct`, `ddrescue -d`) or SG_IO for
  sector-exact results.
- The kernel locks the tray while the device is open; `capabilities_page.
  lock_state` in `optical identify` shows it.
- If a test is killed with SIGKILL, the drive goes away with the process (the
  kernel removes the target when its control file closes); a data view may
  leave a stale FUSE mount: `fusermount3 -u DIR`.
