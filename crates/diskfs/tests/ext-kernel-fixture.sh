#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make ext images whose files were written and deleted by the Linux kernel
# (so the jbd2 journal holds what it holds on a real disk), for
# tests/ext_kernel.rs. Needs sudo for loop-mounting image files it creates
# itself in OUTDIR; touches nothing else.
#
#   crates/diskfs/tests/ext-kernel-fixture.sh OUTDIR
#   DS_EXT_KERNEL_FIXTURE=OUTDIR cargo test -p drivesalvage-diskfs --test ext_kernel
#
# Produces OUTDIR/src (the files), NAME.img + NAME.deleted (paths deleted
# after a journal commit) for ext4, ext3 (1 KiB), ext4 1 KiB 64bit +
# metadata_csum and ext4 inline_data, plus crash.img: an ext4 volume copied
# while mounted, right after a commit, so its journal still needs replaying,
# and crash-replayed.img: the same after `e2fsck -fy` replayed it.
set -euo pipefail
out=${1:?usage: $0 OUTDIR}
mkdir -p "$out"
cd "$out"
mnt=$(mktemp -d)
cleanup() {
  if mountpoint -q "$mnt"; then sudo umount "$mnt"; fi
  rmdir "$mnt"
}
trap cleanup EXIT

rm -rf src
mkdir -p src/many src/unicode src/big src/deep/a/b/c/d/e src/tiny
for i in $(seq -w 0 99); do
  head -c $(( (10#$i * 7919) % 9000 )) /dev/urandom >"src/many/file$i.bin"
done
head -c 12345 /dev/urandom >"src/unicode/日本語のファイル.dat"
head -c 5000 /dev/urandom >"src/unicode/blåbær ✓.txt"
head -c 3145745 /dev/urandom >src/big/large.bin
head -c 1234 /dev/urandom >src/deep/a/b/c/d/e/leaf.txt
head -c 50 /dev/urandom >src/tiny/fifty
head -c 1 /dev/urandom >src/tiny/one

del=(/many/file10.bin /many/file11.bin /big/large.bin "/unicode/日本語のファイル.dat" /tiny/fifty /deep/a/b/c/d/e/leaf.txt)
for spec in "ext4:-t ext4" "ext3:-t ext3 -b 1024" "ext4k:-t ext4 -b 1024 -O 64bit,metadata_csum" "ext4inl:-t ext4 -O inline_data"; do
  name=${spec%%:*}
  read -r -a args <<<"${spec#*:}"
  rm -f "$name.img"
  mke2fs -q -F "${args[@]}" "$name.img" 96M
  sudo mount -o loop "$name.img" "$mnt"
  sudo cp -a src/. "$mnt/"
  sync
  sleep 6 # past the 5 s commit interval: the creation is in the log
  for f in "${del[@]}"; do sudo rm -f "$mnt$f"; done
  sudo rm -rf "$mnt/deep/a/b"
  sync
  sudo umount "$mnt"
  printf '%s\n' "${del[@]}" >"$name.deleted"
done

# A crash image: copied while mounted, after the commit but before the
# metadata reached its home location.
rm -f crash.img live.img
mke2fs -q -F -t ext4 live.img 96M
sudo mount -o loop,commit=1 live.img "$mnt"
sudo cp -a src/. "$mnt/"
# No sync: wait for the 1 s journal commit only. The metadata is then in the
# log, while its home blocks are still dirty in the kernel's buffer cache
# (written back only after ~30 s), so the copy needs the journal.
sleep 3
cp --sparse=always live.img crash.img
sudo umount "$mnt"
rm -f live.img
# The oracle: the same image with the journal replayed by e2fsck.
cp --sparse=always crash.img crash-replayed.img
e2fsck -fy crash-replayed.img >/dev/null 2>&1 || true
if ! dumpe2fs -h crash.img 2>/dev/null | grep -q needs_recovery; then
  echo "note: crash.img does not need recovery (the kernel wrote everything back already)"
fi
echo "fixture ready in $out"
