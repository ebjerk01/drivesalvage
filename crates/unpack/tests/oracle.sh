#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make archives with real tools (black boxes), damaged copies with matching
# ddrescue mapfiles, and the SHA-256 of every original file, for
# tests/oracle.rs:
#   crates/unpack/tests/oracle.sh DIR
#   DS_UNPACK_FIXTURE=DIR cargo test -p drivesalvage-unpack --test oracle
# Uses GNU tar, bsdtar, GNU cpio, Info-ZIP zip, gzip, bzip2, xz and zstd
# when installed (each missing tool's cases are skipped).
# No pipefail: `yes | head` ends `yes` with SIGPIPE.
set -eu
out=${1:?usage: oracle.sh DIR}
mkdir -p "$out"
out=$(cd "$out" && pwd)
src=$out/src
rm -rf "$src" "$out"/a "$out"/cases.tsv "$out"/sums.tsv
mkdir -p "$src" "$out/a"

# ---- the files ----
cd "$src"
mkdir -p docs/deep/er photos "$(printf 'n%.0s' {1..60})"/"$(printf 'm%.0s' {1..70})" uni
head -c 3000000 /dev/urandom > photos/big.bin
head -c 70000 /dev/urandom > photos/mid.bin
for i in $(seq 1 40); do
  head -c $((i * 997)) /dev/urandom > "docs/r$i.bin"
  yes "line $i of a compressible text file for the archive tests" | head -c $((i * 1500)) > "docs/deep/t$i.txt"
done
yes 'zzzz' | head -c 500000 > docs/deep/er/zeros-ish.txt
: > docs/empty
printf 'long name\n' > "$(printf 'n%.0s' {1..60})/$(printf 'm%.0s' {1..70})/file-with-a-long-path.txt"
printf 'unicode\n' > "uni/élève-üñîçødé.txt"
ln -s ../docs/r1.bin photos/link
ln docs/r2.bin docs/hard
truncate -s 2000000 photos/sparse.bin
head -c 4096 /dev/urandom | dd of=photos/sparse.bin bs=4096 seek=100 conv=notrunc 2>/dev/null
head -c 4096 /dev/urandom | dd of=photos/sparse.bin bs=4096 seek=400 conv=notrunc 2>/dev/null
find . -type f -print0 | sort -z | xargs -0 sha256sum | sed 's#  \./#\t#' |
  awk -F'\t' '{print $2 "\t" $1}' > "$out/sums.tsv"

# A small tree for formats with short name limits.
small=$out/small
rm -rf "$small"; mkdir -p "$small/d"
cd "$small"
for i in $(seq 1 20); do head -c $((i * 1531)) /dev/urandom > "d/s$i.bin"; done
yes small | head -c 9000 > d/text.txt
find . -type f -print0 | sort -z | xargs -0 sha256sum | sed 's#  \./#\t#' |
  awk -F'\t' '{print $2 "\t" $1}' > "$out/sums-small.tsv"

case_line() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$out/cases.tsv"; }
have() { command -v "$1" >/dev/null 2>&1; }

# ---- archives ----
cd "$src"
A=$out/a
have tar && {
  tar --format=gnu -S -cf "$A/gnu.tar" . && case_line gnu.tar sums.tsv intact -
  tar --format=posix -S -cf "$A/pax.tar" . && case_line pax.tar sums.tsv intact -
  (cd "$small" && tar --format=ustar -cf "$A/ustar.tar" . && tar --format=v7 -cf "$A/v7.tar" .)
  case_line ustar.tar sums-small.tsv intact -
  case_line v7.tar sums-small.tsv intact -
  # A multi-volume set: the second volume starts with a continuation.
  tar --format=gnu -M -L 1024 -cf "$A/mv1.tar" -f "$A/mv2.tar" -f "$A/mv3.tar" -f "$A/mv4.tar" photos/big.bin docs 2>/dev/null || true
  for v in mv2 mv3 mv4; do [ -s "$A/$v.tar" ] && case_line "$v.tar" sums.tsv volume -; done
}
have bsdtar && { bsdtar --format pax -cf "$A/bsd.tar" . && case_line bsd.tar sums.tsv intact -; }
have cpio && {
  for h in newc crc odc bin; do
    find . -depth -print | cpio -o -H $h --quiet > "$A/$h.cpio" 2>/dev/null && case_line "$h.cpio" sums.tsv intact -
  done
}
have zip && {
  zip -q -r -y "$A/def.zip" . && case_line def.zip sums.tsv intact -
  zip -q -r -y -0 "$A/stored.zip" . && case_line stored.zip sums.tsv intact -
  # Streamed: data descriptors, no sizes in the local headers.
  (cd "$small" && find . -type f | sort | zip -q -fd - -@ > "$A/stream.zip" 2>/dev/null || zip -q -r - . > "$A/stream.zip")
  case_line stream.zip sums-small.tsv intact -
}
have gzip && [ -f "$A/pax.tar" ] && {
  gzip -6 -c "$A/pax.tar" > "$A/pax.tar.gz" && case_line pax.tar.gz sums.tsv intact -
  # Multi-member: the tar cut into 256 KiB pieces, each gzipped.
  rm -f "$A/multi.tar.gz"
  split -b 262144 -d -a 4 "$A/pax.tar" "$out/piece."
  for p in "$out"/piece.*; do gzip -c "$p" >> "$A/multi.tar.gz"; rm "$p"; done
  case_line multi.tar.gz sums.tsv intact -
}
have bzip2 && [ -f "$A/gnu.tar" ] && { bzip2 -c "$A/gnu.tar" > "$A/gnu.tar.bz2" && case_line gnu.tar.bz2 sums.tsv intact -; }
have xz && [ -f "$A/gnu.tar" ] && { xz -c "$A/gnu.tar" > "$A/gnu.tar.xz" && case_line gnu.tar.xz sums.tsv intact -; }
have zstd && [ -f "$A/gnu.tar" ] && { zstd -q -c "$A/gnu.tar" > "$A/gnu.tar.zst" && case_line gnu.tar.zst sums.tsv intact -; }
have gzip && [ -f "$A/newc.cpio" ] && { gzip -c "$A/newc.cpio" > "$A/newc.cpio.gz" && case_line newc.cpio.gz sums.tsv intact -; }

# ---- damaged copies: 64 KiB of zeros at 40 % plus a mapfile ----
damage() {
  local name=$1 sums=$2 size at len=65536
  size=$(stat -c %s "$A/$name")
  [ "$size" -gt $((len * 4)) ] || return 0
  at=$(( (size * 2 / 5) / 512 * 512 ))
  cp "$A/$name" "$A/dmg-$name"
  dd if=/dev/zero of="$A/dmg-$name" bs=1 seek="$at" count=$len conv=notrunc 2>/dev/null
  printf '# Mapfile\n0x0 + 1\n0x0 %#x +\n%#x %#x -\n%#x %#x +\n' \
    "$at" "$at" "$len" $((at + len)) $((size - at - len)) > "$A/dmg-$name.map"
  case_line "dmg-$name" "$sums" damaged "dmg-$name.map"
}
while IFS=$'\t' read -r name sums kind _; do
  [ "$kind" = intact ] && damage "$name" "$sums"
done < <(cat "$out/cases.tsv")
# Zip without its central directory (the end cut off).
if [ -f "$A/def.zip" ]; then
  size=$(stat -c %s "$A/def.zip")
  head -c $((size - 20000)) "$A/def.zip" > "$A/nocd.zip"
  case_line nocd.zip sums.tsv nocd -
fi
echo "oracle fixture in $out: $(wc -l < "$out/cases.tsv") cases"
