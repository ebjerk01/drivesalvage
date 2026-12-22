#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: re-read a kit's disc in a second drive (see docs/HWTEST.md).
#
#   reread.sh --kit KIT_DIR --from DIR.dsr --device SERIAL [--dev /dev/srN]
#             [--out DIR] [--passes N] [--read-offset N|auto] [--mock]
#
# Read-only. The disc (burned by enhanced-cd.sh or dvd-data.sh, scratched or
# not) goes into another drive. First this drive's own read, compared with the
# kit's truth; then a copy of an earlier project (--from, e.g. the last
# scratch step's read.dsr) is completed with `optical recover` in this drive,
# and the combined result is compared again: what the second drive adds.

set -u
. "$(dirname "$0")/lib.sh"

KIT= FROM= PASSES=3 HW_READ_OFFSET=auto HW_Q='?'
while (($#)); do
  if hw_common_arg "$@"; then shift "$HW_SHIFT"; continue; fi
  case $1 in
    --kit) KIT=$2 ;;
    --from) FROM=$2 ;;
    --passes) PASSES=$2 ;;
    --read-offset) HW_READ_OFFSET=$2 ;;
    -h|--help) sed -n '3,12p' "$0"; exit 0 ;;
    *) HW_KIT=reread hw_die "unknown option $1 (see --help)" ;;
  esac
  HW_OPTIONS+=("$1" "$2")
  shift 2
done
HW_KIT=reread
[[ -n $KIT ]] || hw_die "--kit KIT_DIR is required (the result folder of enhanced-cd.sh or dvd-data.sh)"
[[ -n $FROM && -f $FROM/manifest.json ]] || hw_die "--from DIR.dsr is required (a project read in the first drive)"
hw_use_kit "$KIT"

hw_find_device
hw_result_dir reread
hw_say "this drive alone"
hw_check own "$PASSES"
hw_say "the earlier project completed in this drive"
cp -a "$FROM" "$HW_RESULT/combined.dsr" || hw_die "cannot copy $FROM"
hw_step combined-recover "$HW_DS" optical recover --project "$HW_RESULT/combined.dsr" \
  --drive "$HW_DEV" --passes "$PASSES" --json
hw_evaluate combined "$HW_RESULT/combined.dsr"
"${HW_TOOL[@]}" summary "$HW_RESULT" combined >"$HW_RESULT/combined-summary.json"
hw_step compare "${HW_TOOL[@]}" compare "$HW_RESULT/own-summary.json" "$HW_RESULT/combined-summary.json"
cat "$HW_RESULT/logs/compare.out"
hw_finish
