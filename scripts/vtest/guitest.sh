#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# End-to-end test of the Slint Disc backup page (drivesalvage-gui) against a
# DSTEST virtual drive with replayed damage: backup, retry and re-export,
# driven from the keyboard through Slint's testing backend (no window).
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
exit $status
