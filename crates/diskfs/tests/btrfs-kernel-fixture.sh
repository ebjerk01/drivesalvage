#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make btrfs images written by the Linux kernel, for tests/btrfs_kernel.rs:
# files deleted after a commit (del.img), and a two-device RAID1 volume
# (raid1a.img + raid1b.img). Needs sudo for loop devices and mounting image
# files it creates itself in OUTDIR; touches nothing else.
#
#   crates/diskfs/tests/btrfs-kernel-fixture.sh OUTDIR
#   DS_BTRFS_KERNEL_FIXTURE=OUTDIR cargo test -p drivesalvage-diskfs --test btrfs_kernel
#
# Produces OUTDIR/src (the files), del.img + del.deleted (paths deleted
# after a commit; their content is in OUTDIR/deleted-src), raid1a.img and
# raid1b.img (src copied in; data and metadata RAID1).
set -euo pipefail
out=${1:?usage: $0 OUTDIR}
mkdir -p "$out"
cd "$out"
out=$(pwd)
mnt=$(mktemp -d)
loops=()
cleanup() {
  if mountpoint -q "$mnt"; then sudo umount "$mnt"; fi
  for l in "${loops[@]}"; do sudo losetup -d "$l" 2>/dev/null || true; done
  rmdir "$mnt"
}
trap cleanup EXIT

rm -rf src deleted-src
mkdir -p src/many src/big src/keep deleted-src/gone
for i in $(seq -w 0 79); do
  head -c $(( (10#$i * 7919) % 9000 + 1 )) /dev/urandom >"src/many/file$i.bin"
done
head -c 3000000 /dev/urandom >src/big/random.bin
seq 1 200000 >src/big/numbers.txt
echo keep >src/keep/k.txt

# del.img: files written, committed, then deleted.
rm -f del.img
truncate -s 512M del.img
mkfs.btrfs -q -f del.img
l=$(sudo losetup -f --show del.img); loops+=("$l")
sudo mount -o compress=zstd "$l" "$mnt"
sudo cp -r src/. "$mnt"/
sudo mkdir "$mnt/gone"
for i in $(seq -w 0 19); do
  head -c $(( 10#$i * 5000 + 100 )) /dev/urandom >"deleted-src/gone/v$i.bin"
done
seq 1 50000 >deleted-src/gone/text.txt
sudo cp deleted-src/gone/* "$mnt/gone/"
sync; sudo btrfs filesystem sync "$mnt"
sleep 1
: >del.deleted
for f in deleted-src/gone/*; do
  sudo rm "$mnt/gone/$(basename "$f")"
  echo "/gone/$(basename "$f")" >>del.deleted
done
sync
sudo umount "$mnt"
sudo losetup -d "$l"; loops=()

# raid1a.img + raid1b.img.
rm -f raid1a.img raid1b.img
truncate -s 512M raid1a.img raid1b.img
a=$(sudo losetup -f --show raid1a.img); loops+=("$a")
b=$(sudo losetup -f --show raid1b.img); loops+=("$b")
sudo mkfs.btrfs -q -f -d raid1 -m raid1 "$a" "$b"
sudo btrfs device scan "$a" "$b" >/dev/null
sudo mount "$a" "$mnt"
sudo cp -r src/. "$mnt"/
sync
sudo umount "$mnt"
sudo btrfs device scan --forget "$a" "$b" 2>/dev/null || true
sudo losetup -d "$a" "$b"; loops=()
sudo chown "$(id -u):$(id -g)" del.img raid1a.img raid1b.img
echo "fixture ready in $out"
