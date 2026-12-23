#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# End-to-end tests of the Slint app (drivesalvage-gui) against DSTEST
# virtual drives, driven from the keyboard through Slint's testing backend
# (no window): the Disc backup page on a disc with replayed damage (backup,
# retry and re-export), then the Audio CD page on an audio CD (secure rip
# and verify), then Disk rescue of an image file and a Files copy from the
# rescued image; then an Error correction create/verify/repair of a scratch
# image and a File backup run plus restore of a scratch folder (diff -r).
#
#   scripts/vtest/guitest.sh [WORKDIR]
#
# Run from the repository on a machine with vhba and xorriso. Uses only the
# DSTEST drive it creates: the app is limited to it by
# DRIVESALVAGE_GUI_VENDOR and DRIVESALVAGE_GUI_DRIVES. Exit status 0 when
# the test passed.
set -uo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
here=$repo/scripts/vtest

cargo build -q -p drivesalvage || exit 2
cargo test -q -p drivesalvage-gui --test vdrive --no-run || exit 2
cargo test -q -p drivesalvage-gui --test disk_e2e --no-run || exit 2
cargo test -q -p drivesalvage-gui --test ecc_e2e --test fbackup_e2e --no-run || exit 2
target=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
export DRIVESALVAGE=${DRIVESALVAGE:-$target/debug/drivesalvage}
# shellcheck source=lib.sh
. "$here/lib.sh"

work=${1:-$(mktemp -d "${TMPDIR:-/tmp}/vtest-gui.XXXXXX")}
mkdir -p "$work"
cleanup() { vtest_stop; }
trap cleanup EXIT

# A DVD image with photos-sized files, and sectors 300..303 unreadable.
mkdir -p "$work/tree/photos"
for i in $(seq 1 40); do head -c 30000 /dev/urandom >"$work/tree/photos/p$i.jpg"; done
echo hello >"$work/tree/README.TXT"
command -v xorriso >/dev/null || { echo "xorriso is needed" >&2; exit 2; }
xorriso -as mkisofs -quiet -V VTESTVOL -J -R -o "$work/test.iso" "$work/tree" 2>/dev/null
size=$(stat -c %s "$work/test.iso")
printf '# Mapfile\n0x0 +\n0x0 0x%x +\n0x%x 0x%x -\n0x%x 0x%x +\n' \
  $((2048 * 300)) $((2048 * 300)) $((2048 * 3)) $((2048 * 303)) $((size - 2048 * 303)) >"$work/damage.map"

vtest_start "$work/test.iso" --media dvd --replay "$work/damage.map" || exit 1
echo "virtual drive: $VTEST_SR ($VTEST_ADDR)"
mkdir -p "$work/backups"
DS_GUI_E2E_FOLDER=$work/backups DRIVESALVAGE_GUI_VENDOR=DSTEST DRIVESALVAGE_GUI_DRIVES=$VTEST_SR \
  cargo test -q -p drivesalvage-gui --test vdrive -- --nocapture
status=$?
if [[ $status -eq 0 ]]; then echo "PASS  gui backup, retry and re-export"; else echo "FAIL  gui e2e"; fi
vtest_stop

# An audio CD of two tracks (random samples: every read agrees).
head -c $((2352 * 1500)) /dev/urandom >"$work/audio.bin"
printf 'FILE "audio.bin" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:10:00\n' >"$work/audio.cue"
vtest_start "$work/audio.cue" || exit 1
echo "virtual drive: $VTEST_SR ($VTEST_ADDR), audio CD"
mkdir -p "$work/rips"
DS_GUI_E2E_AUDIO=$work/rips DRIVESALVAGE_GUI_VENDOR=DSTEST DRIVESALVAGE_GUI_DRIVES=$VTEST_SR \
  cargo test -q -p drivesalvage-gui --test vdrive audio -- --nocapture
astatus=$?
if [[ $astatus -eq 0 ]]; then echo "PASS  gui audio CD rip and verify"; else echo "FAIL  gui audio CD"; fi
# Disk rescue of an image file (an ext4 file system made from a folder;
# no disk and no loop device), then Files: read the rescued image and copy
# everything out, compared with the folder.
dstatus=0
if command -v mkfs.ext4 >/dev/null; then
  mkdir -p "$work/disktree/docs/2025" "$work/disktree/photos" "$work/rescues"
  for i in $(seq 1 12); do head -c $((20000 + i * 977)) /dev/urandom >"$work/disktree/photos/img$i.jpg"; done
  echo "minutes of the meeting" >"$work/disktree/docs/2025/notes.txt"
  head -c 300000 /dev/urandom >"$work/disktree/docs/report.pdf"
  rm -f "$work/disk.img"
  truncate -s 32M "$work/disk.img"
  mkfs.ext4 -q -F -d "$work/disktree" -L VTESTDISK "$work/disk.img" || dstatus=2
  if [[ $dstatus -eq 0 ]]; then
    # The rescue's work log goes to a state folder of its own.
    DS_GUI_E2E_DISK=$work/disk.img DS_GUI_E2E_TREE=$work/disktree DS_GUI_E2E_RESCUE=$work/rescues \
      DRIVESALVAGE_GUI_VENDOR=DSTEST XDG_STATE_HOME=$work/state \
      cargo test -q -p drivesalvage-gui --test disk_e2e -- --nocapture
    dstatus=$?
  fi
  if [[ $dstatus -eq 0 ]]; then echo "PASS  gui disk rescue and files copy"; else echo "FAIL  gui disk rescue"; fi
else
  echo "SKIP  gui disk rescue (mkfs.ext4 is needed)"
fi
# Error correction of a scratch image: create, verify, damage, repair.
estatus=0
# ==== ecc (begin) ====
# A scratch image of random data: the Error correction page (real backend)
# protects it, verifies it, damages 3 blocks, finds them and writes a
# repaired copy, which must equal the original.
mkdir -p "$work/ecc"
rm -f "$work/ecc/"*
head -c $((2048 * 600)) /dev/urandom >"$work/ecc/scratch.iso"
cp "$work/ecc/scratch.iso" "$work/ecc-original.iso"
DS_GUI_E2E_ECC=$work/ecc/scratch.iso XDG_STATE_HOME=$work/state \
  cargo test -q -p drivesalvage-gui --test ecc_e2e -- --nocapture || estatus=1
if [[ $estatus -eq 0 ]] && ! cmp -s "$work/ecc-original.iso" "$work/ecc/scratch-repaired.iso"; then
  echo "the repaired copy differs from the original"
  estatus=1
fi
if [[ $estatus -eq 0 ]]; then echo "PASS  gui error correction create, verify, repair"; else echo "FAIL  gui error correction"; fi
# ==== ecc (end) ====
# File backup of a scratch folder: run, then restore, compared with diff -r.
fstatus=0
# ==== fbackup (begin) ====
# A scratch folder (nested folders, random files, an empty file) backed up
# through the page into a new repository, then restored through the page
# into a new folder. The job file and its log go to scratch config and
# state folders; no schedule (timer) is switched on.
fb=$work/fbackup
rm -rf "$fb"
mkdir -p "$fb/fbsrc/docs/2026/q4" "$fb/fbsrc/photos" "$fb/fbsrc/empty-dir" "$fb/config" "$fb/state"
for i in $(seq 1 9); do head -c $((1000 + i * 37777)) /dev/urandom >"$fb/fbsrc/photos/img$i.jpg"; done
head -c 2500000 /dev/urandom >"$fb/fbsrc/docs/big.bin"
echo "budget for the fourth quarter" >"$fb/fbsrc/docs/2026/q4/notes.txt"
: >"$fb/fbsrc/docs/empty.txt"
DS_GUI_E2E_FB_SRC=$fb/fbsrc DS_GUI_E2E_FB_REPO=$fb/repo DS_GUI_E2E_FB_RESTORE=$fb/restored \
  XDG_CONFIG_HOME=$fb/config XDG_STATE_HOME=$fb/state \
  cargo test -q -p drivesalvage-gui --test fbackup_e2e -- --nocapture
fstatus=$?
if [[ $fstatus -eq 0 ]]; then
  diff -r "$fb/fbsrc" "$fb/restored/fbsrc" || fstatus=1
fi
if [[ $fstatus -eq 0 ]]; then echo "PASS  gui file backup, check and restore (diff -r)"; else echo "FAIL  gui file backup"; fi

# ==== fbackup (end) ====
[[ $status -eq 0 && $astatus -eq 0 && $dstatus -eq 0 && $estatus -eq 0 && $fstatus -eq 0 ]]
