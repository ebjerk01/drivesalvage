#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# burntest: burn through the Linux kernel onto DSTEST virtual recorders
# (`drivesalvage vdrive mount --recorder MEDIA --save BASE`) and check the
# result three ways: our verify pass, a read back through the kernel after the
# tray is reloaded, and the disc the recorder saved when its tray opened.
# Independent burners (wodim, cdrdao, growisofs, xorriso) burn onto the same
# recorder as oracles for the recorder's emulation.
#
#   DRIVESALVAGE=target/release/drivesalvage scripts/vtest/burntest.sh [WORKDIR]
#
# Needs vhba (see docs/VTEST.md), python3, xorriso; optional: cd-info,
# cdparanoia, wodim, cdrdao, growisofs (their cases are skipped without them).
# Every device used is checked to be a DSTEST VIRTUAL RECORDER before
# anything is written to it. Exit status: 0 when nothing failed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

DS=$VTEST_BIN
W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/burntest.XXXXXX")}
mkdir -p "$W" || exit 2
W=$(cd "$W" && pwd)
pass=0 fail=0 skipped=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
bad() { echo "FAIL  $*"; fail=$((fail + 1)); }
skip() { echo "SKIP  $*"; skipped=$((skipped + 1)); }
have() { command -v "$1" >/dev/null 2>&1; }

# check NAME COMMAND...: runs COMMAND with its output in $W/NAME.log.
check() {
  local name=$1
  shift
  if "$@" >"$W/$name.log" 2>&1; then ok "$name"; else bad "$name (log: $W/$name.log)"; fi
}

for t in python3 xorriso; do
  have "$t" || { echo "burntest: $t is needed" >&2; exit 2; }
done

# The device must be the recorder this script started: vendor DSTEST,
# product VIRTUAL RECORDER (never a real drive).
guard() {
  local s=/sys/class/block/${VTEST_SR#/dev/}/device
  [[ $(tr -d ' ' <"$s/vendor") == DSTEST && $(cat "$s/model") == "VIRTUAL RECORDER"* ]] || {
    echo "burntest: $VTEST_SR is not a DSTEST VIRTUAL RECORDER; stopping" >&2
    stop
    exit 3
  }
}

# start NAME MEDIA: a recorder with a blank MEDIA, saved to $W/NAME.*; its
# command trace goes to $W/NAME.trace when it stops.
CASE=
start() {
  rm -f "$W/$1".{json,iso,cue,bin,trace}
  CASE=$1
  DRIVESALVAGE_VDRIVE_TRACE=1 vtest_start --recorder "$2" --save "$W/$1" || return 1
  guard
}

stop() {
  vtest_stop_pid "${VTEST_PID:-}"
  VTEST_PID=
  [[ -n ${VTEST_DIR:-} && -n $CASE ]] && grep -v '^vdrive trace: .* -> GOOD' "$VTEST_DIR/stderr" \
    >"$W/$CASE.trace" 2>/dev/null
  [[ -n ${VTEST_DIR:-} && -n $CASE ]] && cp "$VTEST_DIR/stderr" "$W/$CASE.fulltrace" 2>/dev/null
  vtest_stop
}

identity() {
  "$DS" burn "$VTEST_SR" --info --json |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["identity"])'
}

# reload: the host opens and closes the tray, so the kernel reads the new
# capacity (as after burning on a real drive); the recorder saves its disc
# when the tray opens.
reload() {
  eject "$VTEST_SR" && sleep 0.5 && eject -t "$VTEST_SR" && sleep 1
  local i
  for ((i = 0; i < 20; i++)); do
    dd if="$VTEST_SR" of=/dev/null bs=2048 count=1 iflag=direct status=none 2>/dev/null && return 0
    sleep 0.5
  done
}

# same_prefix FILE REF: FILE starts with REF and the rest is zeros (padding).
same_prefix() {
  python3 - "$1" "$2" <<'EOF'
import sys
a = open(sys.argv[1], "rb").read()
b = open(sys.argv[2], "rb").read()
if a[:len(b)] != b:
    sys.exit(f"{sys.argv[1]} differs from {sys.argv[2]}")
if a[len(b):].strip(b"\0"):
    sys.exit(f"{sys.argv[1]} has non-zero data after {len(b)} bytes")
print(f"{sys.argv[1]}: {len(b)} bytes equal, {len(a) - len(b)} bytes of padding")
EOF
}

# kernel_read REF: the disc read through /dev/srN equals REF.
kernel_read() {
  local n=$(($(stat -c %s "$1") / 2048))
  dd if="$VTEST_SR" bs=2048 count="$n" iflag=direct status=none | cmp - "$1"
}

# result_ok FILE: a burn --json result that completed and verified.
result_ok() {
  python3 - "$1" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
if "outcome" not in r:
    sys.exit(r.get("error", "no outcome"))
o, v = r["outcome"], r.get("verify") or {}
print(r["result"])
if not o["completed"] or o["cancelled"]:
    sys.exit("not completed")
if not v.get("ok"):
    sys.exit("verify failed")
EOF
}

# saved_state BASE KEY=VALUE...: fields of BASE.json's disc.
saved_state() {
  python3 - "$@" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1] + ".json"))
for kv in sys.argv[2:]:
    k, v = kv.split("=", 1)
    got = d["disc"].get(k, d.get(k))
    if str(got).lower() != v.lower():
        sys.exit(f"{k}: {got!r}, expected {v}")
print({k: d["disc"][k] for k in ("finalized", "sessions", "tracks")})
EOF
}

echo "burntest in $W with $DS"

# ---- Sources -----------------------------------------------------------------
mkdir -p "$W/src/sub"
python3 - "$W/src" <<'EOF'
import os, sys
d = sys.argv[1]
rnd = os.urandom(5_000_000)
open(os.path.join(d, "big.bin"), "wb").write(rnd)
open(os.path.join(d, "sub", "notes.txt"), "w").write("burned through the kernel\n" * 100)
EOF
xorriso -as mkisofs -quiet -R -J -V BURNTEST -o "$W/data.iso" "$W/src" 2>"$W/mkisofs.log" ||
  { echo "burntest: xorriso -as mkisofs failed" >&2; exit 2; }

# Three audio tracks (distinct tones), as one little-endian BIN for our CUE
# and as WAV files for cdrdao.
python3 - "$W" <<'EOF'
import math, struct, sys, wave
w = sys.argv[1]
sizes = [600, 450, 375]  # sectors
tracks = []
for n, s in enumerate(sizes):
    frames = s * 588
    f = 220.0 * (n + 2)
    pcm = bytearray()
    for i in range(frames):
        v = int(12000 * math.sin(2 * math.pi * f * i / 44100))
        pcm += struct.pack("<hh", v, -v)
    tracks.append(bytes(pcm))
    with wave.open(f"{w}/t{n + 1}.wav", "wb") as o:
        o.setnchannels(2); o.setsampwidth(2); o.setframerate(44100)
        o.writeframes(bytes(pcm))
open(f"{w}/audio.bin", "wb").write(b"".join(tracks))
cue = ['CATALOG 0123456789012', 'TITLE "Virtual Album"', 'PERFORMER "Test Performer"',
       'FILE "audio.bin" BINARY']
pos = 0
for n, s in enumerate(sizes):
    cue.append(f"  TRACK {n + 1:02} AUDIO")
    cue.append(f'    TITLE "Song {n + 1}"')
    cue.append('    PERFORMER "Test Performer"')
    if n == 0:
        cue.append("    ISRC NOXYZ2600001")
    cue.append(f"    INDEX 01 {pos // 4500:02}:{pos // 75 % 60:02}:{pos % 75:02}")
    pos += s
open(f"{w}/audio.cue", "w").write("\n".join(cue) + "\n")
toc = ['CD_DA', 'CATALOG "0123456789012"',
       'CD_TEXT { LANGUAGE_MAP { 0 : EN } LANGUAGE 0 { TITLE "Virtual Album" PERFORMER "Test Performer" } }']
for n in range(len(sizes)):
    toc += ["TRACK AUDIO",
            f'CD_TEXT {{ LANGUAGE 0 {{ TITLE "Song {n + 1}" PERFORMER "Test Performer" }} }}',
            f'AUDIOFILE "t{n + 1}.wav" 0']
open(f"{w}/audio.toc", "w").write("\n".join(toc) + "\n")
EOF
cd "$W" || exit 2

# ---- Our burner ----------------------------------------------------------------
# data_case NAME MEDIA [burn options]: burn data.iso, verify, read back, save.
data_case() {
  local name=$1 media=$2
  shift 2
  start "$name" "$media" || { bad "$name: recorder did not start"; return; }
  local id
  id=$(identity)
  check "$name-dry-run" bash -c "'$DS' burn '$VTEST_SR' data.iso $* | grep -q 'Dry run'"
  "$DS" burn "$VTEST_SR" data.iso "$@" --write --confirm "$id" --json >"$W/$name.result" 2>"$W/$name.err"
  check "$name-burn-verify" result_ok "$W/$name.result"
  reload
  check "$name-kernel-read" kernel_read data.iso
  if [[ $media == cd* ]] && have cd-info; then
    check "$name-cd-info" bash -c "cd-info --no-device-info -C '$VTEST_SR' | grep -q 'ISO 9660'"
  fi
  stop
  check "$name-saved-iso" same_prefix "$W/$name.iso" data.iso
  local closed=finalized=true
  [[ $media == bd-re || $media == dvd+rw || $media == dvd-ram ]] && closed=formatted=true
  check "$name-saved-state" saved_state "$W/$name" "$closed"
}

data_case cdr-tao cd-r
data_case dvdpr dvd+r
data_case dvdmr-dao dvd-r --mode dao
data_case bdr bd-r
data_case bdre bd-re

# CD-R session at once: three audio tracks with CD-TEXT, catalog and ISRC.
start cdr-sao-audio cd-r && {
  id=$(identity)
  "$DS" burn "$VTEST_SR" audio.cue --write --confirm "$id" --json >"$W/cdr-sao-audio.result" 2>"$W/cdr-sao-audio.err"
  check cdr-sao-audio-burn-verify result_ok "$W/cdr-sao-audio.result"
  reload
  if have cd-info; then
    cd-info --no-device-info --no-cddb -C "$VTEST_SR" >"$W/cdr-sao-audio.cd-info" 2>&1
    check cdr-sao-audio-cd-text bash -c "grep -q 'Virtual Album' '$W/cdr-sao-audio.cd-info' &&
      grep -q 'Song 3' '$W/cdr-sao-audio.cd-info' && grep -q 'Test Performer' '$W/cdr-sao-audio.cd-info'"
    check cdr-sao-audio-mcn grep -q 'Media Catalog Number (MCN): 0123456789012' "$W/cdr-sao-audio.cd-info"
  else
    skip "cdr-sao-audio-cd-text (no cd-info)"
  fi
  if have cdparanoia; then
    # Track 2, ripped bit-exact, equals its part of the BIN.
    check cdr-sao-audio-rip bash -c "cdparanoia -q -d '$VTEST_SR' -r 2 '$W/rip2.raw' &&
      cmp '$W/rip2.raw' <(dd if=audio.bin bs=2352 skip=600 count=450 status=none)"
  else
    skip "cdr-sao-audio-rip (no cdparanoia)"
  fi
  stop
  check cdr-sao-audio-saved-cue bash -c "grep -q 'TITLE \"Song 2\"' '$W/cdr-sao-audio.cue' &&
    grep -q 'CATALOG 0123456789012' '$W/cdr-sao-audio.cue' && grep -q 'ISRC NOXYZ2600001' '$W/cdr-sao-audio.cue'"
  check cdr-sao-audio-saved-bin bash -c "cmp <(dd if='$W/cdr-sao-audio.bin' bs=2352 count=1425 status=none) audio.bin"
}

# Simulation: everything runs, nothing is recorded.
start cdr-sim cd-r && {
  id=$(identity)
  "$DS" burn "$VTEST_SR" data.iso --simulate --write --confirm "$id" --json >"$W/cdr-sim.result" 2>"$W/cdr-sim.err"
  check cdr-sim-completed bash -c "grep -Eq '\"simulated\": ?true' '$W/cdr-sim.result'"
  check cdr-sim-still-blank bash -c "'$DS' burn '$VTEST_SR' --info | grep -q blank"
  stop
}

# Multisession: an open first session, then a second appended.
start cdr-multi cd-r && {
  id=$(identity)
  "$DS" burn "$VTEST_SR" data.iso --multisession --write --confirm "$id" --json >"$W/cdr-multi-1.result" 2>"$W/cdr-multi-1.err"
  check cdr-multi-first result_ok "$W/cdr-multi-1.result"
  nwa=$("$DS" burn "$VTEST_SR" --info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["drive"]["next_writable"])')
  "$DS" burn "$VTEST_SR" data.iso --append-at "$nwa" --write --confirm "$id" --json >"$W/cdr-multi-2.result" 2>"$W/cdr-multi-2.err"
  check cdr-multi-second result_ok "$W/cdr-multi-2.result"
  stop
  check cdr-multi-saved saved_state "$W/cdr-multi" finalized=true
  check cdr-multi-saved-cue grep -q 'REM SESSION 02' "$W/cdr-multi.cue"
}

# Ctrl-C mid-burn: the disc is left in a defined state and the exit says so.
start cdr-cancel cd-r && {
  id=$(identity)
  "$DS" burn "$VTEST_SR" data.iso --write --confirm "$id" --progress jsonl >"$W/cdr-cancel.out" 2>&1 &
  bp=$!
  for ((i = 0; i < 100; i++)); do
    grep -q '"phase":"write"' "$W/cdr-cancel.out" 2>/dev/null && break
    sleep 0.05
  done
  kill -INT "$bp"
  wait "$bp"
  rc=$?
  check cdr-cancel-exit test "$rc" -ne 0
  check cdr-cancel-state bash -c "'$DS' burn '$VTEST_SR' --info | grep -Eq 'CD-R (blank|appendable|finalized|damaged|.*session)'"
  stop
}

# ---- Independent burners as oracles ----------------------------------------
oracle_data() { # NAME MEDIA COMMAND... ({sr}/{sg} replaced)
  local name=$1 media=$2
  shift 2
  start "$name" "$media" || { bad "$name: recorder did not start"; return; }
  local a cmd=()
  for a in "$@"; do a=${a//\{sr\}/$VTEST_SR}; a=${a//\{sg\}/$VTEST_SG}; cmd+=("$a"); done
  check "$name-burn" timeout 600 "${cmd[@]}"
  # The burner may have ejected; close the tray and let the kernel re-read.
  eject -t "$VTEST_SR" 2>/dev/null
  reload
  check "$name-kernel-read" kernel_read data.iso
  stop
  check "$name-saved-iso" same_prefix "$W/$name.iso" data.iso
}

if have wodim; then
  oracle_data wodim-cdr-tao cd-r wodim -v dev={sg} -tao -data data.iso
else
  skip "wodim (not installed)"
fi
oracle_data xorriso-cdr cd-r xorriso -drive_class banned /dev/sr0 -as cdrecord -v dev={sr} data.iso
oracle_data xorriso-dvdpr dvd+r xorriso -drive_class banned /dev/sr0 -as cdrecord -v dev={sr} data.iso
oracle_data xorriso-bdr bd-r xorriso -drive_class banned /dev/sr0 -as cdrecord -v dev={sr} data.iso
if have growisofs; then
  oracle_data growisofs-dvdpr dvd+r growisofs -dvd-compat -Z {sr}=data.iso
else
  skip "growisofs (not installed)"
fi
if have cdrdao; then
  start cdrdao-sao cd-r && {
    check cdrdao-sao-burn timeout 600 cdrdao write --device "$VTEST_SG" --driver generic-mmc -n audio.toc
    eject -t "$VTEST_SR" 2>/dev/null
    reload
    if have cd-info; then
      cd-info --no-device-info --no-cddb -C "$VTEST_SR" >"$W/cdrdao-sao.cd-info" 2>&1
      check cdrdao-sao-cd-text grep -q 'Virtual Album' "$W/cdrdao-sao.cd-info"
    fi
    stop
    check cdrdao-sao-saved-bin bash -c "cmp <(dd if='$W/cdrdao-sao.bin' bs=2352 count=1425 status=none) audio.bin"
    check cdrdao-sao-saved-cue grep -q 'TITLE "Song 2"' "$W/cdrdao-sao.cue"
  }
else
  skip "cdrdao (not installed)"
fi

echo "burntest: $pass passed, $fail failed, $skipped skipped (logs in $W)"
((fail == 0))
