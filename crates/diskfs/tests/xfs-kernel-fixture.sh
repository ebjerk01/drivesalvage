#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make an XFS image written by the Linux kernel, for tests/xfs_kernel.rs:
# files copied in, then some deleted (del.img). Needs sudo for a loop device
# and mounting the image file it creates itself in OUTDIR; touches nothing
# else.
#
#   crates/diskfs/tests/xfs-kernel-fixture.sh OUTDIR
#   DS_XFS_KERNEL_FIXTURE=OUTDIR cargo test -p drivesalvage-diskfs --test xfs_kernel
#
# Produces OUTDIR/src (the files left), del.img, del.deleted (the paths
# deleted) and OUTDIR/deleted-src (their content).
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

rm -rf src deleted-src
mkdir -p src/many src/big src/keep deleted-src/gone deleted-src/many
for i in $(seq -w 0 299); do
  head -c $(( (10#$i * 7919) % 9000 + 1 )) /dev/urandom >"src/many/file$i.bin"
done
head -c 3000000 /dev/urandom >src/big/random.bin
seq 1 200000 >src/big/numbers.txt
echo keep >src/keep/k.txt

rm -f del.img
truncate -s 512M del.img
mkfs.xfs -q -f del.img
loop=$(sudo losetup -f --show del.img)
sudo mount "$loop" "$mnt"
sudo cp -r src/. "$mnt"/
sudo mkdir "$mnt/gone"
for i in $(seq -w 0 19); do
  head -c $(( 10#$i * 5000 + 100 )) /dev/urandom >"deleted-src/gone/v$i.bin"
done
sudo cp deleted-src/gone/* "$mnt/gone/"
# A folder tree removed with rm -r (the folders' own names must come back).
mkdir -p deleted-src/tree/a/b
for i in 1 2 3; do head -c $(( i * 30000 )) /dev/urandom >"deleted-src/tree/a/b/x$i.bin"; done
head -c 12345 /dev/urandom >deleted-src/tree/top.bin
sudo cp -r deleted-src/tree "$mnt/"
sync
: >del.deleted
for i in $(seq -w 0 19); do
  sudo rm "$mnt/gone/v$i.bin"
  echo "/gone/v$i.bin" >>del.deleted
done
sudo rm -r "$mnt/tree"
for f in tree/top.bin tree/a/b/x1.bin tree/a/b/x2.bin tree/a/b/x3.bin; do echo "/$f" >>del.deleted; done
# A few from the big directory too (a leaf/node directory).
for i in 010 150 299; do
  sudo rm "$mnt/many/file$i.bin"
  mv "src/many/file$i.bin" deleted-src/many/
  echo "/many/file$i.bin" >>del.deleted
done
sync
sudo umount "$mnt"
sudo losetup -d "$loop"; loop=
sudo chown "$(id -u):$(id -g)" del.img
echo "fixture ready in $out"
