#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Mock run of every hardware test kit, on DSTEST virtual drives (vhba) that
# this script starts and stops itself: no real drive is touched.
#
#   DRIVESALVAGE=path/to/drivesalvage scripts/hwtest/mock.sh [--work DIR]
#
# - the guards: no --device, a real-mode run on a virtual drive, a missing or
#   foreign node, a wrong serial, a wrong or missing confirmation, the BD kit
#   without --allow-drive-state: each must refuse (exit 2);
# - enhanced-cd.sh on a virtual CD-R recorder (2 minutes of audio, a small
#   ECC data session); then the saved disc, replayed with damage maps, through
#   scratch-step.sh (clean, light, heavy) and reread.sh (a second drive with
#   other damage);
# - dvd-data.sh on a virtual DVD-R recorder, one damaged scratch step;
# - bd-speed.sh on the DVD image presented as a BD.
# Needs vhba (sudo modprobe vhba) and xorriso. Exit 0 when everything passed.

set -u
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/../vtest/lib.sh"
export DRIVESALVAGE=${DRIVESALVAGE:-drivesalvage}
W=
while (($#)); do
  case $1 in
    --work) W=$2; shift 2 ;;
    -h|--help) sed -n '3,17p' "$0"; exit 0 ;;
    *) echo "mock: unknown option $1" >&2; exit 2 ;;
  esac
done
W=${W:-./hwtest-mock-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$W" && W=$(cd "$W" && pwd) || exit 2
OUT=$W/results
TOOL=(python3 -I "$HERE/hwtool.py")
PASS=0 FAIL=0
ok() { echo "PASS  mock: $*"; PASS=$((PASS + 1)); }
ko() { echo "FAIL  mock: $*"; FAIL=$((FAIL + 1)); }
PIDS=()
cleanup() {
  local p
  for p in "${PIDS[@]}"; do vtest_stop_pid "$p"; done
}
trap cleanup EXIT

# start SERIAL VTEST_START_ARGS...: a DSTEST drive with this serial; refuses
# (and stops everything) if the node is not a DSTEST drive.
start() {
  local serial=$1
  shift
  vtest_start "$@" --serial "$serial" || return 1
  PIDS+=("$VTEST_PID")
  local v
  v=$(tr -d ' ' <"/sys/class/block/${VTEST_SR#/dev/}/device/vendor")
  [[ $v == DSTEST ]] || { echo "mock: $VTEST_SR is not a DSTEST drive; stopping" >&2; exit 3; }
  echo "== drive $serial: $VTEST_SR"
}
stop() { vtest_stop; }

# expect_refusal NAME CMD...: the command must exit 2.
expect_refusal() {
  local name=$1 code
  shift
  "$@" >"$W/$name.log" 2>&1 </dev/null
  code=$?
  if [[ $code == 2 ]]; then ok "guard $name ($(tail -1 "$W/$name.log"))"; else ko "guard $name: exit $code"; fi
}

# check NAME PYTHON_EXPR SUMMARY.json: a condition on a step summary (s).
check() {
  if python3 -I -c 'import json,sys; s=json.load(open(sys.argv[2])); sys.exit(0 if eval(sys.argv[1]) else 1)' \
    "$2" "$3" 2>"$W/check.err"; then ok "$1"; else ko "$1 ($2; $3)"; fi
}

# check2 NAME PYTHON_EXPR A.json B.json: a condition on two summaries (a, b).
check2() {
  if python3 -I -c 'import json,sys; a=json.load(open(sys.argv[2])); b=json.load(open(sys.argv[3])); sys.exit(0 if eval(sys.argv[1]) else 1)' \
    "$2" "$3" "$4" 2>"$W/check.err"; then ok "$1"; else ko "$1 ($2; $3 $4)"; fi
}

# ---- Enhanced CD ------------------------------------------------------------
start DSTESTCD01 --recorder cd-r --save "$W/cd" || { ko "no virtual recorder (vhba loaded?)"; exit 1; }
CD_SR=$VTEST_SR
expect_refusal no-device bash "$HERE/enhanced-cd.sh" --mock --dev "$CD_SR"
expect_refusal real-mode-on-virtual bash "$HERE/enhanced-cd.sh" --device DSTESTCD01 --dev "$CD_SR" --out "$W/guard"
expect_refusal missing-node bash "$HERE/enhanced-cd.sh" --mock --device DSTESTCD01 --dev /dev/sr99 --out "$W/guard"
expect_refusal mock-without-dev bash "$HERE/enhanced-cd.sh" --mock --device DSTESTCD01 --out "$W/guard"
expect_refusal wrong-serial bash "$HERE/enhanced-cd.sh" --mock --device NOPE --dev "$CD_SR" --out "$W/guard"
expect_refusal wrong-confirm bash -c ". '$HERE/lib.sh'; HW_KIT=t HW_CONFIRM=X:CD-R; hw_confirm DSTESTCD01:CD-R"
expect_refusal no-confirm-no-terminal bash -c ". '$HERE/lib.sh'; HW_KIT=t; hw_confirm DSTESTCD01:CD-R"
if bash -c ". '$HERE/lib.sh'; HW_KIT=t HW_CONFIRM=DSTESTCD01:CD-R; hw_confirm DSTESTCD01:CD-R" </dev/null; then
  ok "guard confirm accepted when it matches"
else
  ko "guard confirm: a matching --confirm was refused"
fi
[[ ! -e $W/guard ]] || [[ -z $(ls -A "$W/guard") ]] && ok "guards wrote no result folder" || ko "a guard left a result folder"

if bash "$HERE/enhanced-cd.sh" --mock --dev "$CD_SR" --device DSTESTCD01 --minutes 2 --tracks 4 \
  --files-mb 4 --ecc-blocks 9000 --read-offset 0 --passes 2 --out "$OUT"; then
  ok "enhanced-cd kit"
else
  ko "enhanced-cd kit"
fi
stop
KIT=$(ls -d "$OUT"/enhanced-cd-* 2>/dev/null | head -1)
[[ -n $KIT && -s $W/cd.bin ]] || { ko "no enhanced-cd kit or saved disc"; exit 1; }
check "baseline audio sample-exact" 's["audio-compare"]["identical"] and s["rip-compare"]["identical"]' "$KIT/baseline-summary.json"
check "baseline files and ECC data exact" 's["files"]["differ"] == 0 and s["files"]["missing"] == 0 and s["ecc_repaired_exact"]' "$KIT/baseline-summary.json"

# Damage maps over the saved BIN (session 1 audio, then session 2 data).
A=$(python3 -I -c 'import json,sys; print(sum(t["sectors"] for t in json.load(open(sys.argv[1]))["tracks"]))' "$KIT/truth/audio/audio.json")
D=$("${TOOL[@]}" get "$KIT/kit.json" data_sectors)
"${TOOL[@]}" damagemap "$W/cd.bin" 2352 "$W/light.map" 3000:2 $((A + 1000)):6 $((A + 3000)):6 $((A + 5000)):6
heavy=()
for ((l = 1000; l < 4000; l += 30)); do heavy+=("$l:3"); done
for ((l = A + 500; l < A + D - 500; l += 40)); do heavy+=("$l:20"); done
"${TOOL[@]}" damagemap "$W/cd.bin" 2352 "$W/heavy.map" "${heavy[@]}"
"${TOOL[@]}" damagemap "$W/cd.bin" 2352 "$W/other.map" $((A + 7000)):4

step() { # N LABEL [MAP]
  local n=$1 label=$2 replay=()
  [[ -n ${3:-} ]] && replay=(--replay "$3")
  start DSTESTCD01 "$W/cd.cue" --media cdr "${replay[@]}" >/dev/null || { ko "step $n: no drive"; return; }
  if bash "$HERE/scratch-step.sh" --mock --dev "$VTEST_SR" --device DSTESTCD01 --kit "$KIT" \
    --step "$n" --label "$label" --passes 2 --read-offset 0; then
    ok "scratch step $n ($label)"
  else
    ko "scratch step $n ($label)"
  fi
  stop
}
step 0 "clean"
step 1 "light damage" "$W/light.map"
step 2 "heavy damage" "$W/heavy.map"
S0=$(ls -d "$KIT"/scratch/step00-*)/read-summary.json
S1=$(ls -d "$KIT"/scratch/step01-*)/read-summary.json
S2=$(ls -d "$KIT"/scratch/step02-*)/read-summary.json
check "step 0 like the baseline" 's["audio-compare"]["identical"] and s["ecc_repaired_exact"]' "$S0"
check "step 1: audio damaged, ECC repairs the data" 'not s["audio-compare"]["identical"] and s["ecc-verify"]["data.damaged"] + s["ecc-verify"]["data.missing"] > 0 and s["ecc_repaired_exact"]' "$S1"
check "step 2: beyond the ECC" 'not s["ecc_repaired_exact"] and s["merge"]["no_data"] > 0' "$S2"
[[ -s $KIT/scratch/trend.json ]] && ok "trend.json" || ko "no trend.json"

# A second drive with other damage completes the heavy step's project.
start DSTESTCD02 "$W/cd.cue" --media cdr --replay "$W/other.map" >/dev/null || ko "reread: no drive"
if bash "$HERE/reread.sh" --mock --dev "$VTEST_SR" --device DSTESTCD02 --kit "$KIT" \
  --from "$(dirname "$S2")/read.dsr" --passes 2 --read-offset 0 --out "$OUT"; then
  ok "reread kit"
else
  ko "reread kit"
fi
stop
RR=$(ls -d "$OUT"/reread-* | head -1)
check2 "reread: the second drive completes the heavy step" \
  'b["ecc_repaired_exact"] and b["merge"]["no_data"] < a["merge"]["no_data"]' "$S2" "$RR/combined-summary.json"

# ---- DVD ----------------------------------------------------------------------
start DSTESTDV01 --recorder dvd-r --save "$W/dvd" >/dev/null || ko "no DVD recorder"
if bash "$HERE/dvd-data.sh" --mock --dev "$VTEST_SR" --device DSTESTDV01 --files-mb 8 \
  --ecc-blocks 14000 --passes 2 --out "$OUT"; then
  ok "dvd-data kit"
else
  ko "dvd-data kit"
fi
stop
DKIT=$(ls -d "$OUT"/dvd-data-* | head -1)
check "DVD baseline exact" 's["files"]["differ"] == 0 and s["ecc_repaired_exact"]' "$DKIT/baseline-summary.json"
"${TOOL[@]}" damagemap "$W/dvd.iso" 2048 "$W/dvd.map" 2000:32 6000:16
start DSTESTDV01 "$W/dvd.iso" --media dvd --replay "$W/dvd.map" >/dev/null || ko "no DVD drive"
if bash "$HERE/scratch-step.sh" --mock --dev "$VTEST_SR" --device DSTESTDV01 --kit "$DKIT" \
  --step 1 --label "two scratches" --passes 2; then
  ok "DVD scratch step"
else
  ko "DVD scratch step"
fi
stop
check "DVD: ECC repairs two scratches" 's["ecc_repaired_exact"] and s["ecc-verify"]["data.missing"] + s["ecc-verify"]["data.damaged"] > 0' \
  "$(ls -d "$DKIT"/scratch/step01-*)/read-summary.json"

# ---- BD speed ------------------------------------------------------------------
start DSTESTBD01 "$W/dvd.iso" --media bd >/dev/null || ko "no BD drive"
expect_refusal bd-without-allow bash "$HERE/bd-speed.sh" --mock --dev "$VTEST_SR" --device DSTESTBD01 --out "$W/guard"
if ((EUID != 0)); then
  expect_refusal bd-without-root bash "$HERE/bd-speed.sh" --mock --dev "$VTEST_SR" --device DSTESTBD01 \
    --allow-drive-state --out "$W/guard"
fi
# The drive settings need root (or CAP_SYS_RAWIO), also on a virtual drive.
if ((EUID == 0)) || sudo -n true 2>/dev/null; then
  as_root=()
  ((EUID == 0)) || as_root=(sudo -n env "DRIVESALVAGE=$DRIVESALVAGE")
  if "${as_root[@]}" bash "$HERE/bd-speed.sh" --mock --dev "$VTEST_SR" --device DSTESTBD01 \
    --allow-drive-state --range 0..4000 --out "$OUT"; then
    ok "bd-speed kit"
  else
    ko "bd-speed kit"
  fi
  ((EUID == 0)) || sudo -n chown -R "$(id -u):$(id -g)" "$OUT"
else
  echo "SKIP  mock: bd-speed kit (needs root or passwordless sudo for the drive settings)"
fi
stop

echo "mock: $PASS passed, $FAIL failed; results in $OUT"
((FAIL == 0))
