#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: data with RS02 ECC on one blank DVD±R (see docs/HWTEST.md).
#
#   dvd-data.sh --device SERIAL [--dev /dev/srN] [--out DIR] [--confirm ID]
#               [--files-mb N] [--ecc-blocks N] [--speed S] [--passes N] [--mock]
#
# Known files mastered with drivesalvage master (ISO 9660 + Joliet + Rock
# Ridge), augmented with RS02 ECC to fill the disc, burned after a dry run,
# the confirmation and (DVD-R) a simulation; then a baseline read compared
# with the truth (files by SHA-256, the image bit-exact) and a quality scan.
# The result folder is the "kit" that scratch-step.sh and reread.sh use.

set -u
. "$(dirname "$0")/lib.sh"

FILES_MB=1000 SPEED= ECC_BLOCKS= PASSES=2
while (($#)); do
  if hw_common_arg "$@"; then shift "$HW_SHIFT"; continue; fi
  case $1 in
    --files-mb) FILES_MB=$2 ;;
    --ecc-blocks) ECC_BLOCKS=$2 ;;
    --speed) SPEED=$2 ;;
    --passes) PASSES=$2 ;;
    -h|--help) sed -n '3,12p' "$0"; exit 0 ;;
    *) HW_KIT=dvd-data hw_die "unknown option $1 (see --help)" ;;
  esac
  HW_OPTIONS+=("$1" "$2")
  shift 2
done
HW_KIT=dvd-data

hw_find_device
hw_result_dir dvd-data
R=$HW_RESULT
burn_opts=()
[[ -n $SPEED ]] && burn_opts+=(--speed "$SPEED")

hw_step disc-before "$HW_DS" burn "$HW_DEV" --info --json || hw_die "no disc information"
MEDIUM=$(hw_get disc-before drive.medium)
case $MEDIUM in
  dvd-minus-r|dvd-plus-r|dvd-minus-r-dl|dvd-plus-r-dl) ;;
  *) hw_die "the disc is $MEDIUM, not a blank DVD-R or DVD+R" ;;
esac
FREE=$(hw_get disc-before drive.free_blocks)
[[ $FREE =~ ^[0-9]+$ && $FREE -gt 0 ]] || hw_die "the disc has no free blocks (not blank?)"

hw_say "truth: files ($FILES_MB MB)"
hw_step truth-files "${HW_TOOL[@]}" files "$R/truth/files" --mb "$FILES_MB" ||
  hw_die "could not generate the files"
hw_step master "$HW_DS" master "$R/truth/files" -o "$R/data.iso" --joliet --rock-ridge \
  --volid DS_HWTEST --json || { hw_finish; exit 1; }
hw_step ecc "$HW_DS" ecc augment "$R/data.iso" -o "$R/data-ecc.iso" --capacity "${ECC_BLOCKS:-$FREE}" --json ||
  { hw_finish; exit 1; }
rm -f "$R/data.iso"
"${HW_TOOL[@]}" kitfile "$R" dvd-data data-ecc.iso 0 $(($(stat -c %s "$R/data-ecc.iso") / 2048))

hw_burn data "$R/data-ecc.iso" "${burn_opts[@]}" || { hw_finish; exit 1; }
hw_step disc-after "$HW_DS" burn "$HW_DEV" --info --json

hw_say "baseline: read back and compared with the truth"
hw_use_kit "$R"
hw_check baseline "$PASSES"
hw_finish
