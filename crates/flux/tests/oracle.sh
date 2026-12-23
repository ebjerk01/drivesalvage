#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make flux files with Greaseweazle's `gw convert` (a black box, offline: no
# device is used) from random sector images, for tests/oracle.rs:
#   crates/flux/tests/oracle.sh DIR
#   DS_FLUX_FIXTURE=DIR DS_FLUX_GW=$(command -v gw) \
#     cargo test -p drivesalvage-flux --release --test oracle
# GW names the gw program (default: gw in PATH). Install it into a venv:
#   python3 -m venv v && v/bin/pip install git+https://github.com/keirf/greaseweazle@latest
# cases.tsv lists: name, our --format key, source image, flux input.
set -euo pipefail
out=${1:?usage: oracle.sh DIR}
gw=${GW:-gw}
mkdir -p "$out"
out=$(cd "$out" && pwd)
rm -rf "$out"/c "$out"/cases.tsv
mkdir -p "$out/c"
cd "$out/c"

# gw format, our format key, image size
formats="
ibm.1440 pc-1440 1474560
ibm.720 pc-720 737280
ibm.360 pc-360 368640
ibm.1200 pc-1200 1228800
atarist.720 pc-720 737280
amiga.amigados amiga-dd 901120
acorn.dfs.ss acorn-dfs-40 102400
dec.rx01 ibm-3740 256256
apple2.appledos.140 apple2-dos 143360
apple2.prodos.140 apple2-prodos 143360
commodore.1541 c64-1541-40 196608
mac.400 mac-400 409600
mac.800 mac-800 819200
"
while read -r gfmt key size; do
  [[ -n "$gfmt" ]] || continue
  n=${gfmt//./-}
  head -c "$size" /dev/urandom > "$n.img"
  "$gw" convert --format="$gfmt" "$n.img" "$n.scp" >/dev/null
  "$gw" convert --format="$gfmt" "$n.img" "$n.hfe" >/dev/null
  "$gw" convert --format="$gfmt" "$n.img" "$n-v3.hfe::version=3" >/dev/null
  mkdir -p "kf-$n"
  "$gw" convert --format="$gfmt" "$n.img" "kf-$n/track00.0.raw" >/dev/null
  for input in "$n.scp" "$n.hfe" "$n-v3.hfe" "kf-$n"; do
    printf '%s\t%s\t%s\t%s\n' "$input" "$key" "$out/c/$n.img" "$out/c/$input" >> "$out/cases.tsv"
  done
done <<< "$formats"
echo "oracle.sh: $(wc -l < "$out/cases.tsv") cases in $out"
