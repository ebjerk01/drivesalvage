#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make HFS and HFS+ images written by the Linux kernel, for
# tests/hfs_kernel.rs: hfsplus.img (HFS+), hfsx.img (case-sensitive HFSX),
# journaled.img (HFS+ with a journal, written with -o force) and hfs.img
# (HFS standard), each with OUTDIR/src copied in. Needs sudo for loop
# devices and mounting the image files it creates itself in OUTDIR; touches
# nothing else.
#
#   crates/diskfs/tests/hfs-kernel-fixture.sh OUTDIR
#   DS_HFS_KERNEL_FIXTURE=OUTDIR cargo test -p drivesalvage-diskfs --test hfs_kernel
set -euo pipefail
out=${1:?usage: $0 OUTDIR}
mkdir -p "$out"
cd "$out"
out=$(pwd)
mnt=$(mktemp -d)
loop=
cleanup() {
  if mountpoint -q "$mnt"; then sudo umount "$mnt"; fi
  if [ -n "$loop" ]; then sudo losetup -d "$loop" 2>/dev/null || true; fi
  rmdir "$mnt"
}
trap cleanup EXIT

rm -rf src src-hfs
mkdir -p src/many src/big src/deep/a/b/c/d/e src/unicode src/empty
for i in $(seq -w 0 199); do
  head -c $(( (10#$i * 7919) % 9000 + 1 )) /dev/urandom >"src/many/file$i.bin"
done
head -c 3000017 /dev/urandom >src/big/random.bin
seq 1 200000 >src/big/numbers.txt
echo bottom >src/deep/a/b/c/d/e/leaf.txt
head -c 5000 /dev/urandom >"src/unicode/blåbærsyltetøy ✓.txt"
head -c 1234 /dev/urandom >"src/unicode/日本語.dat"
: >src/empty.txt
# HFS standard: 31-character Mac OS Roman names, no deep Unicode.
mkdir -p src-hfs/many src-hfs/big
for i in $(seq -w 0 199 | head -50); do cp "src/many/file$i.bin" src-hfs/many/; done
cp src/big/random.bin src-hfs/big/

make() { # name mkfs-command... ; then fill from $src
  local name=$1 src=$2 opts=$3; shift 3
  rm -f "$name"
  truncate -s 256M "$name"
  "$@" "$name" >/dev/null
  loop=$(sudo losetup -f --show "$name")
  sudo mount $opts "$loop" "$mnt"
  sudo cp -r "$src"/. "$mnt"/
  if [ "$src" = src ]; then
    sudo ln -s ../big/numbers.txt "$mnt/many/link"
    sudo ln "$mnt/big/numbers.txt" "$mnt/hardlink.txt"
  fi
  sync
  sudo umount "$mnt"
  sudo losetup -d "$loop"; loop=
  sudo chown "$(id -u):$(id -g)" "$name"
}
make hfsplus.img src "-t hfsplus" mkfs.hfsplus -v DSTest
make hfsx.img src "-t hfsplus" mkfs.hfsplus -s -v DSTestX
make journaled.img src "-t hfsplus -o force" mkfs.hfsplus -J -v DSTestJ
make hfs.img src-hfs "-t hfs" mkfs.hfs -v DSTestS
# The source as the volumes hold it (the hard link reads as a second copy).
cp src/big/numbers.txt src/hardlink.txt
echo "fixture ready in $out"
