#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: an Enhanced CD on one blank CD-R (see docs/HWTEST.md).
#
#   enhanced-cd.sh --device SERIAL [--dev /dev/srN] [--out DIR] [--confirm ID]
#                  [--minutes M] [--tracks N] [--files-mb N] [--ecc-blocks N] [--speed S]
#                  [--write-offset N|auto] [--read-offset N|auto] [--passes N]
#                  [--mock]
#
# Session 1: generated audio with CD-TEXT, a catalog number, ISRCs, pregaps
# and an index 02, left open. Session 2: known files in an ISO 9660 image
# mastered for the session's start, with RS02 ECC filling the rest of the
# disc, closing the disc. Each session: dry run, confirmation, simulation
# (tray reloaded, the disc must still be the same), burn with verify. Then a
# baseline: everything read back and compared with the truth (audio
# sample-exact, files by SHA-256, the ECC data bit-exact), a quality scan.
# The result folder is the "kit" that scratch-step.sh and reread.sh use.
#
# Needs xorriso (to master the ISO for session 2's start address).

set -u
. "$(dirname "$0")/lib.sh"

MINUTES=30 TRACKS=6 FILES_MB=100 SPEED= WOFF= ECC_BLOCKS= PASSES=3 HW_READ_OFFSET=auto
while (($#)); do
  if hw_common_arg "$@"; then shift "$HW_SHIFT"; continue; fi
  case $1 in
    --minutes) MINUTES=$2 ;;
    --tracks) TRACKS=$2 ;;
    --files-mb) FILES_MB=$2 ;;
    --ecc-blocks) ECC_BLOCKS=$2 ;;
    --speed) SPEED=$2 ;;
    --write-offset) WOFF=$2 ;;
    --read-offset) HW_READ_OFFSET=$2 ;;
    --passes) PASSES=$2 ;;
    -h|--help) sed -n '3,19p' "$0"; exit 0 ;;
    *) HW_KIT=enhanced-cd hw_die "unknown option $1 (see --help)" ;;
  esac
  HW_OPTIONS+=("$1" "$2")
  shift 2
done
HW_KIT=enhanced-cd
command -v xorriso >/dev/null || hw_die "xorriso is needed to master session 2"

hw_find_device
hw_result_dir enhanced-cd
R=$HW_RESULT
burn_opts=()
[[ -n $SPEED ]] && burn_opts+=(--speed "$SPEED")
[[ -n $WOFF ]] && burn_opts+=(--write-offset "$WOFF")

hw_say "truth: generated audio ($MINUTES min, $TRACKS tracks) and files ($FILES_MB MB)"
hw_step truth-audio "${HW_TOOL[@]}" audio "$R/truth/audio" --minutes "$MINUTES" --tracks "$TRACKS" ||
  hw_die "could not generate the audio"
hw_step truth-files "${HW_TOOL[@]}" files "$R/truth/files" --mb "$FILES_MB" ||
  hw_die "could not generate the files"

hw_step disc-before "$HW_DS" burn "$HW_DEV" --info --json || hw_die "no disc information"
[[ $(hw_get disc-before drive.medium) == cd-r ]] ||
  hw_die "the disc is $(hw_get disc-before drive.medium), not a CD-R"

hw_say "session 1: audio, left open"
hw_burn session1 "$R/truth/audio/session1.cue" --multisession "${burn_opts[@]}" ||
  { hw_finish; exit 1; }

hw_step disc-after-session1 "$HW_DS" burn "$HW_DEV" --info --json || { hw_finish; exit 1; }
NWA=$(hw_get disc-after-session1 drive.next_writable)
FREE=$(hw_get disc-after-session1 drive.free_blocks)
[[ $NWA =~ ^[0-9]+$ && $FREE =~ ^[0-9]+$ ]] || hw_die "no next writable address after session 1"
hw_say "session 2 starts at LBA $NWA, $FREE blocks free"

hw_step session2-master xorriso -as mkisofs -quiet -R -J -V DS_HWTEST -C "0,$NWA" \
  -o "$R/session2.iso" "$R/truth/files" || { hw_finish; exit 1; }
hw_step session2-ecc "$HW_DS" ecc augment "$R/session2.iso" -o "$R/session2-ecc.iso" \
  --capacity "${ECC_BLOCKS:-$FREE}" --json || { hw_finish; exit 1; }
rm -f "$R/session2.iso"
SECTORS=$(($(stat -c %s "$R/session2-ecc.iso") / 2048))
"${HW_TOOL[@]}" kitfile "$R" enhanced-cd session2-ecc.iso "$NWA" "$SECTORS"

hw_say "session 2: files with RS02 ECC, closing the disc"
hw_burn session2 "$R/session2-ecc.iso" --mode tao --append-at "$NWA" "${burn_opts[@]}" ||
  { hw_finish; exit 1; }
hw_step disc-after-session2 "$HW_DS" burn "$HW_DEV" --info --json

hw_say "baseline: read back and compared with the truth"
hw_step audio-info "$HW_DS" audio info "$HW_DEV" --json
hw_use_kit "$R"
hw_check baseline "$PASSES"
hw_finish
