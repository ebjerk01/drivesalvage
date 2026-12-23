#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Hardware test kit: SCSI disks, SCSI tape drives and USB-to-SCSI adapters
# (docs/HWTEST.md, "SCSI disks and tapes"). Read-only: nothing here writes
# to a disk or a tape, and the only commands that move a tape (REWIND) are
# sent only with --rewind.
#
#   scripts/hwtest/scsi.sh adapter
#   scripts/hwtest/scsi.sh disk --vendor V --product P [--serial S] [--dev /dev/sdX]
#                               [--sample N] [--image-to DIR] [--run] [--out DIR]
#   scripts/hwtest/scsi.sh tape --vendor V --product P [--serial S] [--dev /dev/nstN]
#                               [--read-to DIR] [--max-files N] [--rewind] [--run] [--out DIR]
#   add --mock to accept only the kernel's scsi_debug devices (for testing)
#
# Without --run it is a dry run: the device is found and checked, and the
# commands are printed, not run. The device is found by its sysfs vendor and
# product (and serial when given), never by a guessed node; exactly one must
# match (--dev narrows it). A disk with a mounted filesystem or swap is
# refused. Results go to a new folder OUT/scsi-KIND-UTCTIME (default
# ./hwtest-results) with each step's output, steps.jsonl and a manifest
# with SHA-256 sums. Images are written only into the folder given with
# --image-to / --read-to, which must be new or empty and not on the device.
set -uo pipefail
DS=${DRIVESALVAGE:-drivesalvage}
KIND=${1:-}
[[ -n $KIND ]] && shift
VENDOR= PRODUCT= SERIAL= DEV= RUN=0 MOCK=0 OUT=${HW_OUT:-./hwtest-results}
SAMPLE=64 IMAGE_TO= READ_TO= MAX_FILES= REWIND=0
die() { echo "scsi.sh: $*" >&2; exit 2; }
while (($#)); do
  case $1 in
    --vendor) VENDOR=$2; shift ;;
    --product) PRODUCT=$2; shift ;;
    --serial) SERIAL=$2; shift ;;
    --dev) DEV=$2; shift ;;
    --out) OUT=$2; shift ;;
    --sample) SAMPLE=$2; shift ;;
    --image-to) IMAGE_TO=$2; shift ;;
    --read-to) READ_TO=$2; shift ;;
    --max-files) MAX_FILES=$2; shift ;;
    --rewind) REWIND=1 ;;
    --run) RUN=1 ;;
    --mock) MOCK=1 ;;
    -h | --help) sed -n '2,23p' "$0"; exit 0 ;;
    *) die "unknown option $1" ;;
  esac
  shift
done
trim() { tr -s ' ' <"$1" 2>/dev/null | sed 's/^ *//; s/ *$//'; }

# ---- adapter: what the SCSI hosts are, from sysfs only ------------------------
if [[ $KIND == adapter ]]; then
  for h in /sys/class/scsi_host/host*; do
    [[ -e $h ]] || continue
    n=${h##*/}
    drv=$(cat "$h/proc_name" 2>/dev/null)
    real=$(readlink -f "$h/device")
    usb=
    p=$real
    while [[ $p != / && -n $p ]]; do
      if [[ -f $p/idVendor ]]; then
        usb="USB $(cat "$p/idVendor"):$(cat "$p/idProduct") $(cat "$p/manufacturer" 2>/dev/null) $(cat "$p/product" 2>/dev/null) $(cat "$p/speed" 2>/dev/null) Mbit/s"
        break
      fi
      p=${p%/*}
    done
    echo "$n: driver ${drv:-?}${usb:+, $usb}"
    for d in /sys/bus/scsi/devices/${n#host}:*:*:*; do
      [[ -f $d/type ]] || continue
      nodes=$(ls "$d/block" "$d/scsi_tape" "$d/scsi_generic" 2>/dev/null | grep -v ':$' | tr '\n' ' ')
      echo "  ${d##*/} type $(cat "$d/type") $(trim "$d/vendor") $(trim "$d/model") $(trim "$d/rev") [$nodes]"
    done
  done
  exit 0
fi
[[ $KIND == disk || $KIND == tape ]] || die "usage: scsi.sh adapter | disk ... | tape ... (--help)"
[[ -n $VENDOR && -n $PRODUCT ]] || die "--vendor and --product are required (as 'scsi.sh adapter' lists them)"
if [[ $MOCK == 1 ]]; then
  [[ $VENDOR == Linux && $PRODUCT == scsi_debug ]] || die "--mock accepts only vendor Linux, product scsi_debug"
elif [[ $VENDOR == Linux && $PRODUCT == scsi_debug ]]; then
  die "scsi_debug is a simulated device: use --mock"
fi

# ---- find the one device --------------------------------------------------------
want_type=0
[[ $KIND == tape ]] && want_type=1
matches=()
for d in /sys/bus/scsi/devices/*:*:*:*; do
  [[ -f $d/type && $(cat "$d/type") == "$want_type" ]] || continue
  [[ $(trim "$d/vendor") == "$VENDOR" && $(trim "$d/model") == "$PRODUCT" ]] || continue
  if [[ $KIND == disk ]]; then
    node=$(ls "$d/block" 2>/dev/null | head -1)
  else
    node=$(ls "$d/scsi_tape" 2>/dev/null | grep -E '^nst[0-9]+$' | head -1)
  fi
  [[ -n $node ]] || continue
  node=/dev/$node
  [[ -z $DEV || $(readlink -f "$DEV") == "$(readlink -f "$node")" ]] || continue
  if [[ -n $SERIAL ]]; then
    s=$(sg_vpd -p sn "$node" 2>/dev/null | sed -n 's/.*serial number: *//p' | tr -d ' ')
    [[ $s == "$SERIAL" ]] || continue
  fi
  matches+=("$node")
done
[[ ${#matches[@]} -eq 1 ]] || die "expected exactly one $KIND '$VENDOR' '$PRODUCT'${SERIAL:+ serial $SERIAL}, found ${#matches[@]}: ${matches[*]} (narrow with --serial or --dev)"
NODE=${matches[0]}
name=${NODE#/dev/}
if [[ $KIND == disk ]]; then
  if grep -qE "^/dev/${name}[0-9]* " /proc/self/mounts || grep -qE "^/dev/${name}[0-9]* " /proc/swaps; then
    die "$NODE (or a partition of it) is mounted or swap: refusing"
  fi
fi
echo "scsi.sh: $KIND $VENDOR $PRODUCT at $NODE"

fresh_dir() { # DIR
  [[ ! -e $1 || -z $(ls -A "$1" 2>/dev/null) ]] || die "$1 exists and is not empty"
  local src dev
  mkdir -p "$1" || die "cannot create $1"
  dev=$(stat -c %d "$1")
  if [[ $KIND == disk ]]; then
    for p in "$NODE" "$NODE"[0-9]*; do
      [[ -b $p ]] || continue
      src=$(stat -L -c %t:%T "$p")
      [[ $(printf '%x:%x' $((dev >> 8)) $((dev & 255))) != "$src" ]] || die "$1 is on the device under test"
    done
  fi
}

# ---- the steps ------------------------------------------------------------------
steps=()
add() { # quoted for the eval below
  local q
  q=$(printf '%q ' "$@")
  steps+=("${q% }")
}
if [[ $KIND == disk ]]; then
  add "$DS" identify "$NODE" --type scsi --json
  add "$DS" identify "$NODE" --type scsi
  add "$DS" identify "$NODE" --json
  add "$DS" logs "$NODE" --type scsi --json
  add "$DS" logs "$NODE" --type scsi
  add sg_inq "$NODE"
  add sg_vpd -p sv "$NODE"
  add sg_readcap -l "$NODE"
  add sg_logs "$NODE"
  add SAMPLE "$SAMPLE"
  if [[ -n $IMAGE_TO ]]; then
    img=("$DS" image "$NODE" "$IMAGE_TO/disk.img" "$IMAGE_TO/disk.map" --allow-device-source
      --command-timeout 30000 --wait-reconnect=300 --case-log "$IMAGE_TO/case.log")
    # A mock run images to a scratch folder that may be on tmpfs.
    [[ $MOCK == 1 ]] && img+=(--allow-unverified-placement)
    add "${img[@]}"
  fi
else
  add "$DS" tape identify "$NODE" --json
  add "$DS" tape identify "$NODE"
  add sg_inq "$NODE"
  add sg_logs "$NODE"
  if [[ -n $READ_TO ]]; then
    r=("$DS" tape read "$NODE" "$READ_TO" --json)
    [[ -n $MAX_FILES ]] && r+=(--max-files "$MAX_FILES")
    [[ $REWIND == 1 ]] && r+=(--rewind --allow-tape-motion)
    add "${r[@]}"
  fi
fi
if [[ $RUN == 0 ]]; then
  echo "Dry run; would run (add --run):"
  printf '  %s\n' "${steps[@]}"
  exit 0
fi
[[ -n $IMAGE_TO ]] && fresh_dir "$IMAGE_TO"
[[ -n $READ_TO ]] && fresh_dir "$READ_TO"

R=$OUT/scsi-$KIND-$(date -u +%Y%m%dT%H%M%SZ)
[[ -e $R ]] && die "$R exists"
mkdir -p "$R/logs" || die "cannot create $R"
failed=0 i=0
for s in "${steps[@]}"; do
  i=$((i + 1))
  log=$R/logs/$(printf '%02d' $i).txt
  t0=$(date +%s.%N)
  if [[ $s == SAMPLE* ]]; then
    # Read-only surface sample: N reads of 1 MiB spread over the disk
    # (O_DIRECT), each timed; nothing is written anywhere but the log.
    n=${s#SAMPLE }
    size=$(($(cat "/sys/class/block/$name/size") * 512))
    rc=0
    for ((k = 0; k < n; k++)); do
      off=$((size / n * k / 1048576))
      s0=$(date +%s.%N)
      if dd if="$NODE" of=/dev/null bs=1M count=1 skip="$off" iflag=direct status=none 2>>"$log"; then
        echo "$off MiB ok $(awk "BEGIN{printf \"%.3f\", $(date +%s.%N) - $s0}") s" >>"$log"
      else
        echo "$off MiB FAILED" >>"$log"; rc=1
      fi
    done
  else
    eval "$s" >"$log" 2>&1
    rc=$?
  fi
  [[ $rc == 0 ]] || failed=$((failed + 1))
  printf '{"step":%d,"command":"%s","exit":%d,"seconds":%s}\n' "$i" "${s//\"/\\\"}" "$rc" \
    "$(awk "BEGIN{printf \"%.3f\", $(date +%s.%N) - $t0}")" >>"$R/steps.jsonl"
  echo "[$rc] $s"
done
(cd "$R" && find . -type f ! -name manifest.sha256 -print0 | sort -z | xargs -0 sha256sum >manifest.sha256)
echo "scsi.sh: results in $R; $failed step(s) failed"
[[ $failed == 0 ]]
