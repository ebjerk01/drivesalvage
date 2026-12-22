#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: read speed and drive retries, opt-in (see docs/HWTEST.md).
#
#   bd-speed.sh --device SERIAL --allow-drive-state [--dev /dev/srN]
#               [--out DIR] [--range FIRST..END] [--read-speed S]
#               [--retry-speed S] [--drive-retries N] [--mock]
#
# Read-only for the disc, but it changes the drive's state: the read speed
# (SET CD SPEED / SET STREAMING) and the drive's own read retries (the
# read-write error recovery mode page), so it runs only with
# --allow-drive-state. Any disc works; it is meant for a BD. Over one range:
# a quality scan and a read at the drive's defaults, then a read with the
# given speed and retries and a quality scan again, side by side. optical
# read saves the drive's settings first and restores and verifies them at the
# end, also after an error or Ctrl-C (they are volatile: a power cycle
# restores them too). Needs root or CAP_SYS_RAWIO on a real drive.

set -u
. "$(dirname "$0")/lib.sh"

ALLOW=0 RANGE= RSPEED=2x RETRY_SPEED=1x RETRIES=
while (($#)); do
  if hw_common_arg "$@"; then shift "$HW_SHIFT"; continue; fi
  case $1 in
    --allow-drive-state) ALLOW=1; HW_OPTIONS+=("$1"); shift; continue ;;
    --range) RANGE=$2 ;;
    --read-speed) RSPEED=$2 ;;
    --retry-speed) RETRY_SPEED=$2 ;;
    --drive-retries) RETRIES=$2 ;;
    -h|--help) sed -n '3,17p' "$0"; exit 0 ;;
    *) HW_KIT=bd-speed hw_die "unknown option $1 (see --help)" ;;
  esac
  HW_OPTIONS+=("$1" "$2")
  shift 2
done
HW_KIT=bd-speed
((ALLOW)) || hw_die "this kit changes the drive's speed and retry settings: add --allow-drive-state"
if [[ $EUID -ne 0 ]] && ! getcap "$(command -v "$HW_DS")" 2>/dev/null | grep -q cap_sys_rawio; then
  hw_die "the drive settings need root or CAP_SYS_RAWIO: run the kit with sudo -E"
fi

hw_find_device
hw_result_dir bd-speed
R=$HW_RESULT
range=()
[[ -n $RANGE ]] && range=(--range "$RANGE")
state=(--allow-drive-state --read-speed "$RSPEED" --retry-speed "$RETRY_SPEED")
[[ -n $RETRIES ]] && state+=(--drive-retries "$RETRIES")

hw_step identify "$HW_DS" optical identify "$HW_DEV" --json
hw_say "at the drive's defaults"
hw_step default-quality? "$HW_DS" quality "$HW_DEV" --method speed "${range[@]}" \
  --graph "$R/default-quality.svg" --json
hw_step default-read "$HW_DS" optical read "$HW_DEV" --project "$R/default.dsr" --passes 1 \
  "${range[@]}" --json
hw_say "read speed $RSPEED, retry speed $RETRY_SPEED${RETRIES:+, drive retries $RETRIES}"
hw_step slow-read "$HW_DS" optical read "$HW_DEV" --project "$R/slow.dsr" --passes 2 \
  "${range[@]}" "${state[@]}" --json
hw_step slow-quality? "$HW_DS" quality "$HW_DEV" --method speed "${range[@]}" \
  --graph "$R/slow-quality.svg" --json
hw_step default-merge "$HW_DS" dsr merge "$R/default.dsr" --json
hw_step slow-merge "$HW_DS" dsr merge "$R/slow.dsr" --json
"${HW_TOOL[@]}" summary "$R" default >"$R/default-summary.json"
"${HW_TOOL[@]}" summary "$R" slow >"$R/slow-summary.json"
hw_step compare "${HW_TOOL[@]}" compare "$R/default-summary.json" "$R/slow-summary.json"
cat "$R/logs/compare.out"
hw_finish
