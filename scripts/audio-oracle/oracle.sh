#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Audio oracle: BIN/CUE audio images in a private CDEmu daemon
# (vendor DSTEST), ripped with drivesalvage and cdparanoia; PCM compared with
# the source BIN and with each other. Usage (Linux, vhba module, cdemu-daemon,
# cdparanoia, flac, sg3-utils; only the CDEmu device this script creates is
# used, checked by its sysfs vendor and a DSTEST INQUIRY):
#   DS=target/release/drivesalvage dbus-run-session -- scripts/audio-oracle/oracle.sh
# Third-party tools are black-box oracles only.
set -uo pipefail
S=$(cd "$(dirname "$0")" && pwd)
DS=${DS:-drivesalvage}
W=${W:-${TMPDIR:-/tmp}/ds-audio-oracle}
[ -e "$W" ] && { echo "$W exists; remove it or set W=DIR" >&2; exit 1; }
mkdir -p "$W"; cd "$W"
python3 "$S/gen.py" "$W" || exit 1

cdemu-daemon --ctl-device=/dev/vhba_ctl --num-devices=1 >"$W/daemon.log" 2>&1 &
DPID=$!
trap 'cdemu unload 0 >/dev/null 2>&1; kill $DPID 2>/dev/null; wait $DPID 2>/dev/null' EXIT
for i in $(seq 30); do cdemu status >/dev/null 2>&1 && break; sleep 0.5; done
cdemu device-id 0 DSTEST "AUDIO ORACLE" "1.00" "DSTEST AUDIO ORACLE" >/dev/null || echo "device-id not set"

find_dev() {
  # Our own daemon's device 0; accepted only if sysfs says CDEmu and a fresh
  # INQUIRY answers the DSTEST vendor string we set.
  read -r _ sr sg < <(cdemu device-mapping | awk '$1=="0"{print $1, $2, $3}')
  [ -n "${sg:-}" ] || return 1
  v=$(tr -d ' ' < "/sys/class/scsi_generic/$(basename "$sg")/device/vendor")
  [ "$v" = CDEmu ] || return 1
  "$DS" optical identify "$sr" --json 2>/dev/null | grep -q '"vendor": "DSTEST"' || return 1
  echo "$sg $sr"
}

pass=0; fail=0
ok() { echo "PASS $*"; pass=$((pass+1)); }
ko() { echo "FAIL $*"; fail=$((fail+1)); }

for disc in plain gaps; do
  echo "=== disc $disc"
  cdemu load 0 "$W/$disc.cue" || { ko "$disc: cdemu load"; continue; }
  sleep 2
  read -r SG SR < <(for i in $(seq 20); do find_dev && break; sleep 0.5; done)
  echo "device $SG $SR"
  [ -n "${SR:-}" ] || { ko "$disc: no DSTEST device"; cdemu unload 0; continue; }
  "$DS" audio info "$SR" > "$disc.info.txt" 2>&1; cat "$disc.info.txt"
  "$DS" audio info "$SR" --json > "$disc.info.json" 2>&1
  for mode in burst paranoid; do
    out="$W/rip-$disc-$mode"
    "$DS" audio rip "$SR" -o "$out" --mode $mode --format flac --progress none > "$out.txt" 2>&1
    echo "rip $mode exit $?"; tail -5 "$out.txt"
  done
  out="$W/rip-$disc-wav"
  "$DS" audio rip "$SR" -o "$out" --mode test-copy --format wav --progress none > "$out.txt" 2>&1
  echo "rip wav exit $?"
  # cdparanoia: whole disc raw (little-endian) and per track.
  mkdir -p "cdp-$disc"; (cd "cdp-$disc" && cdparanoia -q -d "$SR" -B >/dev/null 2>&1; cdparanoia -q -d "$SR" -r -- "1-" all.raw >/dev/null 2>&1)
  python3 "$S/compare.py" "$W" "$disc" && ok "$disc compare" || ko "$disc compare"
  for f in "$W"/rip-$disc-paranoid/*.flac; do
    flac -t -s "$f" 2>/dev/null && ok "flac -t $(basename "$f")" || ko "flac -t $f"
  done
  "$DS" audio verify "$W/rip-$disc-paranoid/disc.json" > /dev/null && ok "$disc verify flac" || ko "$disc verify flac"
  "$DS" audio verify "$W/rip-$disc-wav/disc.json" > /dev/null && ok "$disc verify wav" || ko "$disc verify wav"
  # Offset correction: +30 and -30 samples against the source.
  for off in 30 -30; do
    out="$W/rip-$disc-off$off"
    "$DS" audio rip "$SR" -o "$out" --mode burst --offset=$off --format wav --no-tracks --progress none > "$out.txt" 2>&1
    python3 "$S/compare.py" "$W" "$disc" offset "$off" && ok "$disc offset $off" || ko "$disc offset $off"
  done
  for i in $(seq 20); do cdemu unload 0 2>&1 | tail -1; cdemu status | grep -q "0 *False" && break; sleep 1; done
  cdemu status
done
echo "RESULT pass=$pass fail=$fail"
