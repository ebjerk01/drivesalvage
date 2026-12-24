#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# guitapetest: the desktop app's Data tapes & archives page with the real
# backend on a simulated tape only: the kernel's scsi_debug with ptype=1.
# The script writes three tape files to that simulated tape with mt and dd
# through st (drivesalvage never writes), reads them back with dd as the
# oracle, then runs crates/gui/tests/tape_e2e.rs as root with the app's
# drive filter set to the vendor "Linux" (the test also stops unless the
# only drive listed is Linux/scsi_debug).
#
#   scripts/vtest/guitapetest.sh [WORKDIR]      (from the source tree)
#
# Needs root (or passwordless sudo), mt (mt-st), flock and cargo. Refuses to
# run when scsi_debug is already loaded. Holds /tmp/ds-scsi_debug.lock
# while the module is loaded and unloads it on exit. The tape is found by
# its sysfs vendor/model and type 1 under a scsi_debug host, never by node
# name. Exit status 0 when the test passed.
set -uo pipefail
W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/guitapetest.XXXXXX")}
mkdir -p "$W"
W=$(cd "$W" && pwd)
SUDO=
[[ $(id -u) -eq 0 ]] || SUDO="sudo -n"
for t in mt flock cargo; do
  command -v "$t" >/dev/null || { echo "guitapetest: $t is needed" >&2; exit 2; }
done

# Build first, without the module loaded.
BIN=$(cargo test -p drivesalvage-gui --test tape_e2e --no-run --message-format=json 2>/dev/null |
  python3 -c 'import json,sys
for l in sys.stdin:
    m=json.loads(l)
    if m.get("reason")=="compiler-artifact" and m.get("executable") and "tape_e2e" in m["target"]["name"]:
        print(m["executable"])')
[[ -x $BIN ]] || { echo "guitapetest: the test did not build" >&2; exit 2; }

exec 9>/tmp/ds-scsi_debug.lock
flock -w 600 9 || { echo "guitapetest: another test holds the scsi_debug lock" >&2; exit 2; }
if [[ -d /sys/module/scsi_debug ]]; then
  echo "guitapetest: scsi_debug is already loaded (not ours); not touching it" >&2
  exit 2
fi
cleanup() {
  local i
  for ((i = 0; i < 20; i++)); do
    [[ -d /sys/module/scsi_debug ]] || break
    $SUDO rmmod scsi_debug 2>/dev/null || sleep 1
  done
  [[ -d /sys/module/scsi_debug ]] && echo "guitapetest: could not unload scsi_debug" >&2
}
trap cleanup EXIT
$SUDO modprobe scsi_debug ptype=1 num_tgts=1 dev_size_mb=16 ||
  { echo "guitapetest: modprobe scsi_debug failed" >&2; exit 2; }
udevadm settle 2>/dev/null || sleep 3

NST=
for i in {1..30}; do
  for d in /sys/bus/scsi/devices/*:*:*:*; do
    [[ -f $d/vendor && -f $d/model && -f $d/type ]] || continue
    [[ $(tr -d ' ' <"$d/vendor") == Linux && $(tr -d ' ' <"$d/model") == scsi_debug && $(cat "$d/type") == 1 ]] || continue
    host=${d##*/}; host=host${host%%:*}
    [[ $(cat "/sys/class/scsi_host/$host/proc_name" 2>/dev/null) == scsi_debug ]] || continue
    NST=$(ls "$d/scsi_tape" 2>/dev/null | grep -E '^nst[0-9]+$' | head -1)
  done
  [[ -n $NST ]] && break
  sleep 1
done
[[ -n $NST ]] || { echo "guitapetest: the simulated tape did not appear" >&2; exit 2; }
NST=/dev/$NST
echo "guitapetest: tape $NST in $W"

# Content, written by the script through st; then the dd oracle.
head -c 40960 /dev/urandom >"$W/a.bin"
head -c 131072 /dev/urandom >"$W/b.bin"
head -c 1536 /dev/urandom >"$W/c.bin"
$SUDO mt -f "$NST" rewind
# Variable blocks (scsi_debug's default; GNU cpio's mt has no setblk).
$SUDO mt -f "$NST" setblk 0 2>/dev/null || true
$SUDO dd if="$W/a.bin" of="$NST" bs=10240 status=none
$SUDO dd if="$W/b.bin" of="$NST" bs=65536 status=none
$SUDO dd if="$W/c.bin" of="$NST" bs=512 status=none
$SUDO mt -f "$NST" rewind
mkdir -p "$W/dd"
sizes=
for i in 0 1 2; do
  $SUDO dd if="$NST" of="$W/dd/$i" bs=1M status=none
  sizes+=${sizes:+,}$($SUDO stat -c %s "$W/dd/$i")
done
# Leave the tape away from the start: the page's rewind must bring it back.
$SUDO mt -f "$NST" rewind
$SUDO mt -f "$NST" fsf 1
echo "guitapetest: oracle sizes $sizes"

mkdir -p "$W/out" "$W/home"
$SUDO env HOME="$W/home" XDG_STATE_HOME="$W/home/state" XDG_CONFIG_HOME="$W/home/config" \
  DRIVESALVAGE_GUI_TAPE_E2E=1 DRIVESALVAGE_GUI_TAPE_OUT="$W/out" \
  DRIVESALVAGE_GUI_TAPE_SIZES="$sizes" "$BIN" --nocapture --test-threads=1
rc=$?
[[ $rc -eq 0 ]] && echo "PASS  gui tape read through the page" || echo "FAIL  gui tape read through the page"
exit $rc
