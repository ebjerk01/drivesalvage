# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit library (scripts/hwtest). Source it from bash.
#
# Every kit:
#   - refuses to run without --device SERIAL, the drive's serial number as
#     `drivesalvage optical identify` shows it; the drive is found by that
#     serial (only --dev /dev/srN when given), never by a guessed node;
#   - does a dry run (and a simulation where the medium has one) before any
#     write, and writes only after the burn identity (SERIAL:MEDIUM) is
#     confirmed: typed at the prompt, or given with --confirm;
#   - writes its results to a new folder OUT/KIT-UTCTIME-SERIAL with logs, a
#     steps.jsonl and a manifest.json (every file with its SHA-256);
#   - in --mock mode accepts only DSTEST virtual drives (vhba) and needs
#     --dev; the mock runner (mock.sh) starts those drives itself.
#
# The binary is $DRIVESALVAGE, else `drivesalvage` on PATH.

HW_DS=${DRIVESALVAGE:-drivesalvage}
HW_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
HW_TOOL=(python3 -I "$HW_HERE/hwtool.py")
HW_SERIAL= HW_DEV= HW_MOCK=0 HW_CONFIRM= HW_OUT=${HW_OUT:-./hwtest-results}
HW_RESULT= HW_KIT= HW_DEVICE_JSON='{}' HW_OPTIONS=()
HW_FAILED=0

hw_die() { echo "$HW_KIT: $*" >&2; exit 2; }
hw_say() { echo "== $*"; }

# hw_common_arg ARG VALUE: the options every kit takes; returns 1 for others
# and sets HW_SHIFT to how many words were used.
hw_common_arg() {
  HW_SHIFT=2
  case $1 in
    --device) HW_SERIAL=$2 ;;
    --dev) HW_DEV=$2 ;;
    --out) HW_OUT=$2 ;;
    --confirm) HW_CONFIRM=$2 ;;
    --mock) HW_MOCK=1; HW_SHIFT=1 ;;
    *) return 1 ;;
  esac
  HW_OPTIONS+=("$1")
  [[ $HW_SHIFT == 2 ]] && HW_OPTIONS+=("$2")
  return 0
}

hw_sysfs() { # /dev/srN FIELD
  local f=/sys/class/block/${1#/dev/}/device/$2
  [[ -r $f ]] && tr -s ' ' <"$f" | sed 's/ *$//'
}

# hw_find_device: sets HW_DEV to the drive whose serial is HW_SERIAL and
# HW_DEVICE_JSON to its identity. Real runs skip DSTEST drives; mock runs
# take only DSTEST drives and only the --dev given.
hw_find_device() {
  [[ -n $HW_SERIAL ]] || hw_die "--device SERIAL is required (the drive's serial, see 'drivesalvage optical identify /dev/srN')"
  local cands=() d vendor
  if [[ -n $HW_DEV ]]; then
    cands=("$HW_DEV")
  elif [[ $HW_MOCK == 1 ]]; then
    hw_die "--mock needs --dev /dev/srN (the DSTEST drive the mock runner started)"
  else
    for d in /sys/class/block/sr*; do [[ -e $d ]] && cands+=("/dev/${d##*/}"); done
  fi
  local found=() tmp
  tmp=$(mktemp)
  for d in "${cands[@]}"; do
    vendor=$(hw_sysfs "$d" vendor)
    if [[ $HW_MOCK == 1 && $vendor != DSTEST ]]; then
      hw_die "$d is not a DSTEST virtual drive (vendor '$vendor'); --mock never touches a real drive"
    fi
    [[ $HW_MOCK == 0 && $vendor == DSTEST ]] && continue
    "$HW_DS" optical identify "$d" --json >"$tmp" 2>/dev/null
    if [[ $("${HW_TOOL[@]}" get "$tmp" result.serial) == "$HW_SERIAL" ]]; then
      found+=("$d")
      HW_DEVICE_JSON=$(python3 -I -c 'import json,sys
r=json.load(open(sys.argv[1]))["result"]; i=r.get("inquiry",{})
print(json.dumps({"node":sys.argv[2],"serial":r.get("serial"),"vendor":i.get("vendor","").strip(),
"product":i.get("product","").strip(),"revision":i.get("revision","").strip()}))' "$tmp" "$d")
    fi
  done
  rm -f "$tmp"
  case ${#found[@]} in
    1) HW_DEV=${found[0]} ;;
    0) hw_die "no drive with serial '$HW_SERIAL'${HW_DEV:+ at $HW_DEV}" ;;
    *) hw_die "several drives have serial '$HW_SERIAL' (${found[*]}); give --dev" ;;
  esac
  hw_say "drive: $HW_DEV ($HW_DEVICE_JSON)"
}

# hw_result_dir KIT: the new result folder.
hw_result_dir() {
  HW_KIT=$1
  mkdir -p "$HW_OUT" || hw_die "cannot create $HW_OUT"
  local name
  name=$1-$(date -u +%Y%m%dT%H%M%SZ)-${HW_SERIAL//[^A-Za-z0-9_-]/_}
  mkdir "$HW_OUT/$name" || hw_die "$HW_OUT/$name exists; not overwriting"
  HW_RESULT=$(cd "$HW_OUT/$name" && pwd)
  mkdir "$HW_RESULT/logs"
  hw_say "results: $HW_RESULT"
}

# hw_step NAME CMD...: runs CMD with stdout in logs/NAME.out and stderr in
# logs/NAME.err; records it. A NAME ending in '?' is informational: its
# failure is not counted.
hw_step() {
  local name=$1 t0 code
  shift
  local base=${name%\?}
  t0=$(date +%s%N)
  "$@" >"$HW_RESULT/logs/$base.out" 2>"$HW_RESULT/logs/$base.err"
  code=$?
  "${HW_TOOL[@]}" step "$HW_RESULT" "$name" "$code" "$((($(date +%s%N) - t0) / 1000000))" \
    "logs/$base.out" "$@"
  if [[ $code == 0 ]]; then
    echo "PASS  $base"
  elif [[ $name == *\? ]]; then
    echo "INFO  $base (exit $code; logs/$base.err)"
  else
    echo "FAIL  $base (exit $code; logs/$base.err)"
    HW_FAILED=$((HW_FAILED + 1))
  fi
  return $code
}

# hw_out NAME: the stdout log of a step.
hw_out() { echo "$HW_RESULT/logs/$1.out"; }

# hw_get NAME KEY: a value from a step's JSON output.
hw_get() { "${HW_TOOL[@]}" get "$(hw_out "$1")" "$2"; }

# hw_confirm IDENTITY: may we write? --confirm must equal IDENTITY; on a
# terminal it can be typed instead; --mock confirms DSTEST drives itself.
hw_confirm() {
  local id=$1 typed
  [[ -n $id ]] || hw_die "the dry run gave no burn identity; nothing is written"
  if [[ $HW_MOCK == 1 ]]; then
    [[ $(hw_sysfs "$HW_DEV" vendor) == DSTEST ]] || hw_die "not a DSTEST drive"
    return 0
  fi
  if [[ -n $HW_CONFIRM ]]; then
    [[ $HW_CONFIRM == "$id" ]] && return 0
    hw_die "--confirm '$HW_CONFIRM' is not this drive and disc ($id); nothing is written"
  fi
  [[ -t 0 ]] || hw_die "writing needs --confirm $id (or a terminal to type it)"
  read -r -p "Type $id to write to this disc: " typed
  [[ $typed == "$id" ]] || hw_die "not confirmed; nothing is written"
}

# hw_finish: writes the manifest; exit status 0 when no step failed.
hw_finish() {
  local opts
  opts=$(python3 -I -c 'import json,sys; print(json.dumps(sys.argv[1:]))' "${HW_OPTIONS[@]}")
  "${HW_TOOL[@]}" manifest "$HW_RESULT" "$HW_KIT" "$HW_DEVICE_JSON" "{\"args\": $opts, \"mock\": $HW_MOCK}"
  hw_say "$HW_KIT: $HW_FAILED failed step(s); manifest: $HW_RESULT/manifest.json"
  [[ $HW_FAILED == 0 ]]
}

# hw_burn NAME SOURCE [BURN OPTIONS]: dry run, confirmation, simulation when
# the medium has one (the tray is reloaded after it and a second dry run must
# show the same blank or appendable disc), then the burn with verify.
hw_burn() {
  local name=$1 src=$2 id medium
  shift 2
  hw_step "$name-dry-run" "$HW_DS" burn "$HW_DEV" "$src" "$@" --json || return 1
  id=$(hw_get "$name-dry-run" identity)
  medium=$(hw_get "$name-dry-run" drive.medium)
  hw_confirm "$id"
  case $medium in
    cd-r|cd-rw|dvd-minus-r|dvd-minus-r-dl|dvd-minus-rw)
      hw_step "$name-simulate" "$HW_DS" burn "$HW_DEV" "$src" "$@" --simulate --reload \
        --write --confirm "$id" --json || return 1
      hw_step "$name-dry-run-after-simulate" "$HW_DS" burn "$HW_DEV" "$src" "$@" --json || return 1
      [[ $(hw_get "$name-dry-run-after-simulate" identity) == "$id" ]] ||
        hw_die "the disc changed during the simulation; nothing more is written" ;;
    *) hw_say "$medium has no simulation mode: the dry run is the rehearsal" ;;
  esac
  hw_step "$name" "$HW_DS" burn "$HW_DEV" "$src" "$@" --write --confirm "$id" --json
}

# hw_kit_get KEY: a value of the burn kit's kit.json (HW_KIT_DIR).
# HW_Q='?' makes the comparisons informational (a damaged disc is a result,
# not a failed kit): scratch-step and reread set it.
HW_KIT_DIR= HW_Q=
hw_kit_get() { "${HW_TOOL[@]}" get "$HW_KIT_DIR/kit.json" "$1"; }

# hw_use_kit DIR: the result folder of a burn kit (enhanced-cd, dvd-data),
# whose truth/ the disc is compared with.
hw_use_kit() {
  [[ -f $1/kit.json ]] || hw_die "--kit $1: not a burn kit result folder (no kit.json)"
  HW_KIT_DIR=$(cd "$1" && pwd)
}

# hw_read_disc PREFIX PASSES [READ OPTIONS]: a multi-pass read into
# PREFIX.dsr. Read-only.
hw_read_disc() {
  local p=$1 passes=$2
  shift 2
  hw_step "$p-read$HW_Q" "$HW_DS" optical read "$HW_DEV" --project "$HW_RESULT/$p.dsr" \
    --passes "$passes" "$@" --json
}

# hw_evaluate PREFIX DSR: merges DSR, exports it and compares everything with
# the kit's truth: the audio (sample-exact), the files (SHA-256) and the data
# track's RS02 ECC (verify, repair, repaired == burned). Reads no drive.
hw_evaluate() {
  local p=$1 dsr=$2 kind ex=$HW_RESULT/$1-export img first
  kind=$(hw_kit_get kind)
  mkdir -p "$ex"
  hw_step "$p-merge" "$HW_DS" dsr merge "$dsr" --json
  hw_step "$p-export-user-data" "$HW_DS" dsr export "$dsr" -o "$ex/user-data.iso" \
    --format user-data --json
  if [[ $kind == enhanced-cd ]]; then
    hw_step "$p-export-cue" "$HW_DS" dsr export "$dsr" -o "$ex/disc.cue" --format cue --json
    hw_step "$p-audio-compare$HW_Q" "$HW_DS" audio compare "$HW_KIT_DIR/truth/audio/session1.cue" \
      "$ex/disc.cue" --json
    img=$ex/disc.cue
  else
    img=$ex/user-data.iso
  fi
  hw_step "$p-files" "$HW_DS" disc files "$img" --json
  hw_step "$p-extract" "$HW_DS" disc extract "$img" -o "$HW_RESULT/$p-files" --include-damaged --json
  hw_step "$p-files-check$HW_Q" "${HW_TOOL[@]}" checkfiles "$HW_KIT_DIR/truth/files" \
    "$HW_RESULT/$p-files" "$HW_RESULT/$p-files-check.json"
  first=$(hw_get "$p-export-user-data" first_lba)
  hw_step "$p-data-cut" "${HW_TOOL[@]}" cut "$ex/user-data.iso" 2048 "${first:-0}" \
    "$(hw_kit_get data_start)" "$(hw_kit_get data_sectors)" "$HW_RESULT/$p-data.iso"
  rm -f "$ex/user-data.iso"
  hw_step "$p-ecc-verify$HW_Q" "$HW_DS" ecc verify "$HW_RESULT/$p-data.iso" --json
  hw_step "$p-ecc-repair$HW_Q" "$HW_DS" ecc repair "$HW_RESULT/$p-data.iso" \
    -o "$HW_RESULT/$p-data-repaired.iso" --json
  hw_step "$p-ecc-repaired-equal$HW_Q" cmp "$HW_RESULT/$p-data-repaired.iso" \
    "$HW_KIT_DIR/$(hw_kit_get data_image)"
  rm -f "$HW_RESULT/$p-data-repaired.iso"
}

# hw_check PREFIX PASSES [READ OPTIONS]: everything read from the drive and
# compared with the kit: a multi-pass read, the evaluation, an audio rip of
# an audio session compared with its source, a quality scan. Read-only.
hw_check() {
  local p=$1 passes=$2
  shift 2
  hw_read_disc "$p" "$passes" "$@"
  hw_evaluate "$p" "$HW_RESULT/$p.dsr"
  if [[ $(hw_kit_get kind) == enhanced-cd ]]; then
    hw_step "$p-rip$HW_Q" "$HW_DS" audio rip "$HW_DEV" -o "$HW_RESULT/$p-rip" --name rip --no-tracks \
      --offset "${HW_READ_OFFSET:-auto}" --json
    hw_step "$p-rip-compare$HW_Q" "$HW_DS" audio compare "$HW_KIT_DIR/truth/audio/session1.cue" \
      "$HW_RESULT/$p-rip/rip.cue" --json
  fi
  hw_step "$p-quality?" "$HW_DS" quality "$HW_DEV" --graph "$HW_RESULT/$p-quality.svg" --json
  "${HW_TOOL[@]}" summary "$HW_RESULT" "$p" >"$HW_RESULT/$p-summary.json"
}
