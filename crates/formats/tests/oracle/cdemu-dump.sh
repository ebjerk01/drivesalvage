#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# cdemu-dump.sh - black-box oracle: load a disc image into a CDEmu virtual
# drive and dump what the drive returns (TOC, raw sectors, subchannel).
#
# Usage: cdemu-dump.sh [--sub] [--dvd] [--first-lba N] [--count N]
#                      [--chunk N] IMAGE [IMAGE...] OUTDIR
#
# Outputs in OUTDIR: toc.hex/toc.bin (READ TOC fmt 2, MSF), toc-fmt0.hex/.bin
# (fmt 0, LBA), main.bin (READ CD 2352 B/sector, or READ(10) 2048 with --dvd),
# sub.bin (--sub: 96 B raw P-W per sector), errors.txt, info.txt.
#
# Safety: CDEmu runs on a private D-Bus bus that is torn down on exit; the
# drive is identified via sysfs vendor + the daemon's device mapping and must
# be newly created by this run. No other SCSI device is ever opened.
set -euo pipefail

SUB=0 DVD=0 FIRST=0 COUNT= CHUNK=32 READY_TIMEOUT=60
LOCK=/tmp/ds-cdemu.lock
die() { echo "cdemu-dump: $*" >&2; exit 1; }
usage() { sed -n '7,8p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

ARGS=()
while (($#)); do
  case $1 in
    --sub) SUB=1 ;;
    --dvd) DVD=1 ;;
    --first-lba) FIRST=$2; shift ;;
    --count) COUNT=$2; shift ;;
    --chunk) CHUNK=$2; shift ;;
    -h|--help) usage ;;
    --) shift; ARGS+=("$@"); break ;;
    -*) die "unknown option $1" ;;
    *) ARGS+=("$1") ;;
  esac
  shift
done
((${#ARGS[@]} >= 2)) || usage
OUT=${ARGS[-1]}
IMAGES=()
for f in "${ARGS[@]:0:${#ARGS[@]}-1}"; do
  [[ -f $f ]] || die "no such image: $f"
  IMAGES+=("$(realpath "$f")")
done
[[ $FIRST =~ ^-?[0-9]+$ ]] || die "bad --first-lba"
[[ -z $COUNT || $COUNT =~ ^[0-9]+$ ]] || die "bad --count"
[[ $CHUNK =~ ^[0-9]+$ ]] && ((CHUNK > 0 && CHUNK <= 64)) || die "bad --chunk (1..64)"
((SUB && DVD)) && die "--sub and --dvd are exclusive"
for t in cdemu cdemu-daemon dbus-daemon sg_raw sg_turs sg_inq python3 flock od; do
  command -v $t >/dev/null || die "missing tool: $t"
done
# The desktop must not automount the virtual drive (see README.md).
[[ -f /etc/udev/rules.d/99-drivesalvage-cdemu.rules ]] ||
  die "missing /etc/udev/rules.d/99-drivesalvage-cdemu.rules (no-automount rule)"
mkdir -p "$OUT"
OUT=$(realpath "$OUT")

# Serialise all CDEmu use on this host.
exec 9>"$LOCK"
flock -w 900 9 || die "timeout waiting for $LOCK"

WORK=$(mktemp -d /tmp/ds-cdemu.XXXXXX)
BUSPID= DPID= LOADED=0
cleanup() {
  set +e
  ((LOADED)) && timeout 20 cdemu --bus session unload 0 >/dev/null 2>&1
  if [[ -n $DPID ]]; then kill "$DPID" 2>/dev/null; wait "$DPID" 2>/dev/null; fi
  [[ -n $BUSPID ]] && kill "$BUSPID" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# Private session bus without service activation (nothing auto-starts on it).
cat >"$WORK/bus.conf" <<EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:dir=$WORK</listen>
<policy context="default"><allow send_destination="*" eavesdrop="true"/>
<allow eavesdrop="true"/><allow own="*"/></policy></busconfig>
EOF
{ read -r ADDR; read -r BUSPID; } < <(dbus-daemon --config-file="$WORK/bus.conf" \
  --fork --print-address=1 --print-pid=1)
[[ -n $ADDR && -n $BUSPID ]] || die "could not start private dbus-daemon"
export DBUS_SESSION_BUS_ADDRESS=$ADDR
unset DBUS_SYSTEM_BUS_ADDRESS
CD() { timeout 60 cdemu --bus session "$@"; }

# Remember which CDEmu-looking SCSI devices exist before we start.
scsi_cdemu() {
  local d v
  for d in /sys/class/scsi_device/*; do
    [[ -r $d/device/vendor ]] || continue
    v=$(tr -d ' ' <"$d/device/vendor")
    [[ $v == CDEmu* || $v == DSTEST* ]] && echo "${d##*/}"
  done
  return 0
}
BEFORE=$(scsi_cdemu)

cdemu-daemon --bus session --num-devices 1 --logfile "$WORK/daemon.log" &
DPID=$!

# Wait for the daemon and its device mapping (sr/sg created by vhba).
SR= SG= HCTL=
for _ in $(seq 1 100); do
  kill -0 "$DPID" 2>/dev/null || die "cdemu-daemon exited: $(cat "$WORK/daemon.log")"
  if MAP=$(CD device-mapping 2>/dev/null); then
    read -r SR SG < <(awk '$1=="0"{print $2, $3}' <<<"$MAP") || true
    [[ $SR == /dev/sr* && $SG == /dev/sg* ]] && break
  fi
  SR= SG=; sleep 0.2
done
[[ -n $SR && -n $SG ]] || die "no device mapping from cdemu-daemon"

# Cross-check the mapping against sysfs: new device, CDEmu vendor, same nodes.
for _ in $(seq 1 50); do
  for h in $(scsi_cdemu); do
    grep -qxF "$h" <<<"$BEFORE" && continue
    d=/sys/class/scsi_device/$h/device
    if [[ -e $d/block/${SR#/dev/} && -e $d/scsi_generic/${SG#/dev/} ]]; then
      HCTL=$h; break 2
    fi
  done
  sleep 0.2
done
[[ -n $HCTL ]] || die "CDEmu device $SR/$SG not confirmed in sysfs; refusing"
SYS=/sys/class/scsi_device/$HCTL/device

# Pick an accessible node: sg if rw, else sr (cdrom group), else sudo on sg.
SGRAW=(sg_raw) DEV=$SG
if [[ -r $SG && -w $SG ]]; then :
elif [[ -r $SR ]]; then DEV=$SR; SGRAW=(sg_raw -R)
else SGRAW=(sudo -n sg_raw); fi
SUDO=(); [[ ${SGRAW[0]} == sudo ]] && SUDO=(sudo -n)

CD device-id 0 DSTEST CDEmu-Oracle 1.0 drivesalvage >/dev/null || true
CD load 0 "${IMAGES[@]}" >"$WORK/load.log" 2>&1 || die "cdemu load failed: $(cat "$WORK/load.log")"
LOADED=1

# Wait for medium ready (first TURs report unit attention / becoming ready).
ok=0
for _ in $(seq 1 $((READY_TIMEOUT * 4))); do
  if "${SUDO[@]}" sg_turs "$DEV" >/dev/null 2>&1; then ok=1; break; fi
  sleep 0.25
done
((ok)) || die "medium not ready after ${READY_TIMEOUT}s"

hexdump_file() { od -An -v -tx1 "$1" | sed 's/^ //'; }
# raw <outfile> <len> <cdb bytes...>: run one CDB, data-in to outfile.
raw() {
  local of=$1 len=$2; shift 2
  "${SGRAW[@]}" -t 30 -r "$len" -o "$of" "$DEV" "$@" >/dev/null 2>"$WORK/raw.err"
}
# Keep only the length the response header announces (2-byte length + 2).
trim_toc() {
  local n
  n=$(od -An -tu1 -N2 "$1" | awk '{print $1*256+$2+2}')
  head -c "$n" "$1" >"$1.t" && mv "$1.t" "$1"
}

: >"$OUT/errors.txt"
if raw "$OUT/toc.bin" 65534 43 02 02 00 00 00 01 ff fe 00; then
  trim_toc "$OUT/toc.bin"; hexdump_file "$OUT/toc.bin" >"$OUT/toc.hex"
else
  echo "READ TOC fmt2 failed: $(tr '\n' ' ' <"$WORK/raw.err")" >>"$OUT/errors.txt"
fi
raw "$OUT/toc-fmt0.bin" 65534 43 00 00 00 00 00 00 ff fe 00 ||
  die "READ TOC fmt0 failed: $(cat "$WORK/raw.err")"
trim_toc "$OUT/toc-fmt0.bin"; hexdump_file "$OUT/toc-fmt0.bin" >"$OUT/toc-fmt0.hex"

# Lead-out start (track AAh descriptor) from the LBA-form TOC.
LEADOUT=$(od -An -v -tu1 -j4 "$OUT/toc-fmt0.bin" | tr -s ' \n' ' ' |
  awk '{for(i=1;i+7<=NF;i+=8) if($(i+2)==170) l=(($(i+4)*256+$(i+5))*256+$(i+6))*256+$(i+7); print l}')
if ((DVD)); then
  raw "$WORK/cap" 8 25 00 00 00 00 00 00 00 00 00 || die "READ CAPACITY failed"
  END=$(($(od -An -tu4 --endian=big -N4 "$WORK/cap") + 1))
else
  [[ -n $LEADOUT ]] || die "no lead-out in TOC"
  END=$LEADOUT
fi
[[ -n $COUNT ]] || COUNT=$((END > FIRST ? END - FIRST : 0))

be32() { printf '%02x %02x %02x %02x' $(($1 >> 24 & 255)) $(($1 >> 16 & 255)) $(($1 >> 8 & 255)) $(($1 & 255)); }
be24() { printf '%02x %02x %02x' $(($1 >> 16 & 255)) $(($1 >> 8 & 255)) $(($1 & 255)); }
# read_range <lba> <n> <bytes/sector> <outfile>: one command for n sectors.
read_range() {
  local lba=$1 n=$2 bs=$3 of=$4
  if ((DVD)); then
    raw "$of" $((n * bs)) 28 00 $(be32 "$lba") 00 $(printf '%02x %02x' $((n >> 8)) $((n & 255))) 00
  else
    local subsel=00; ((bs == 2448)) && subsel=01
    raw "$of" $((n * bs)) be 00 $(be32 "$lba") $(be24 "$n") f8 $subsel 00
  fi || return 1
  [[ $(stat -c %s "$of") -eq $((n * bs)) ]]
}
# dump_pass <bytes/sector> <outfile> <tag>: chunked, per-sector retry, zero fill.
dump_pass() {
  local bs=$1 of=$2 tag=$3 lba=$FIRST end=$((FIRST + COUNT)) n s
  : >"$of"
  while ((lba < end)); do
    n=$((end - lba < CHUNK ? end - lba : CHUNK))
    if read_range "$lba" "$n" "$bs" "$WORK/chunk"; then
      cat "$WORK/chunk" >>"$of"
    else
      for ((s = lba; s < lba + n; s++)); do
        if read_range "$s" 1 "$bs" "$WORK/chunk"; then
          cat "$WORK/chunk" >>"$of"
        else
          head -c "$bs" /dev/zero >>"$of"
          echo "$tag lba=$s $(grep -iE 'sense key|additional sense|status' "$WORK/raw.err" | tr -s ' \n' ' ')" >>"$OUT/errors.txt"
        fi
      done
    fi
    lba=$((lba + n))
  done
}

if ((DVD)); then
  dump_pass 2048 "$OUT/main.bin" read10
else
  dump_pass 2352 "$OUT/main.bin" readcd
  if ((SUB)); then
    dump_pass 2448 "$WORK/mainsub.bin" readcd+sub
    # Keep the 96 subchannel bytes; flag if main data differs from the plain pass.
    python3 - "$WORK/mainsub.bin" "$OUT/sub.bin" "$OUT/main.bin" "$OUT/errors.txt" <<'PY'
import sys
src, dst, main, err = sys.argv[1:]
d = open(src, 'rb').read(); m = open(main, 'rb').read()
with open(dst, 'wb') as o:
    o.write(b''.join(d[i + 2352:i + 2448] for i in range(0, len(d), 2448)))
diff = [i // 2448 for i in range(0, len(d), 2448) if d[i:i + 2352] != m[i // 2448 * 2352:i // 2448 * 2352 + 2352]]
if diff:
    open(err, 'a').write(f"main data differs between 2352 and 2448 reads at sector index {diff[:20]}\n")
PY
  fi
fi

{
  echo "# cdemu-dump $(date -u +%FT%TZ) host=$(hostname)"
  echo "images: ${IMAGES[*]}"
  for f in "${IMAGES[@]}"; do echo "  $(stat -c %s "$f") $(sha256sum "$f" | cut -c1-64) $f"; done
  echo "mode: $( ((DVD)) && echo dvd-read10-2048 || echo readcd-2352) sub=$SUB chunk=$CHUNK"
  echo "first_lba: $FIRST count: $COUNT toc_leadout: ${LEADOUT:-?} end: $END"
  echo "device: hctl=$HCTL sr=$SR sg=$SG used=$DEV sysfs_vendor='$(cat "$SYS/vendor")' sysfs_model='$(cat "$SYS/model")'"
  echo; CD version 2>&1; echo; CD status 2>&1; echo; CD device-mapping 2>&1; echo; CD device-id 0 2>&1
  echo; echo "## INQUIRY"; "${SUDO[@]}" sg_inq "$DEV" 2>&1
  echo; echo "## load"; cat "$WORK/load.log"
  echo; echo "## errors: $(wc -l <"$OUT/errors.txt")"
} >"$OUT/info.txt"
echo "cdemu-dump: $COUNT sectors from LBA $FIRST -> $OUT ($(wc -l <"$OUT/errors.txt") error lines)"
