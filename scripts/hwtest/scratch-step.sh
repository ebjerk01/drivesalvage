#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: one step of the scratch protocol (see docs/HWTEST.md).
#
#   scratch-step.sh --kit KIT_DIR --step N --label TEXT --device SERIAL
#                   [--dev /dev/srN] [--out DIR] [--passes N]
#                   [--read-offset N|auto] [--mock]
#
# Read-only. After each round of damage (a fingerprint, a scratch, ...), the
# disc burned by enhanced-cd.sh or dvd-data.sh is read again and compared with
# that kit's truth: what a multi-pass read recovers, whether the audio is
# still sample-exact, which files survive, whether the RS02 ECC repairs the
# data, the quality scan. Results go to a new folder under KIT_DIR/scratch
# (or --out); trend.json there lists every step so far side by side.

set -u
. "$(dirname "$0")/lib.sh"

KIT= STEP= LABEL= PASSES=4 HW_READ_OFFSET=auto HW_Q='?'
while (($#)); do
  if hw_common_arg "$@"; then shift "$HW_SHIFT"; continue; fi
  case $1 in
    --kit) KIT=$2 ;;
    --step) STEP=$2 ;;
    --label) LABEL=$2 ;;
    --passes) PASSES=$2 ;;
    --read-offset) HW_READ_OFFSET=$2 ;;
    -h|--help) sed -n '3,14p' "$0"; exit 0 ;;
    *) HW_KIT=scratch-step hw_die "unknown option $1 (see --help)" ;;
  esac
  HW_OPTIONS+=("$1" "$2")
  shift 2
done
HW_KIT=scratch-step
[[ -n $KIT ]] || hw_die "--kit KIT_DIR is required (the result folder of enhanced-cd.sh or dvd-data.sh)"
[[ $STEP =~ ^[0-9]+$ ]] || hw_die "--step N is required (0 = before any damage)"
[[ -n $LABEL ]] || hw_die "--label TEXT is required (what was done to the disc)"
hw_use_kit "$KIT"
[[ " ${HW_OPTIONS[*]} " == *" --out "* ]] || HW_OUT=$HW_KIT_DIR/scratch

hw_find_device
hw_result_dir "step$(printf %02d "$STEP")"
HW_KIT=scratch-step
printf '{"step": %d, "label": %s}\n' "$STEP" \
  "$(python3 -I -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$LABEL")" >"$HW_RESULT/step.json"
hw_check read "$PASSES"
hw_step trend "${HW_TOOL[@]}" trend "$HW_OUT"
cat "$HW_RESULT/logs/trend.out"
hw_finish
