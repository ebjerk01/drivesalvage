#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make ZFS pools with OpenZFS on image files, for tests/oracle.rs. Needs sudo
# and the zfs tools (OpenZFS 2.2 or later: zstd, blake3, 16 MiB records). Creates only pools
# named PREFIX-* (DS_ZFS_POOL_PREFIX, default dstest-fx; it must start with
# dstest-), on files in OUTDIR, with cachefile=none and the altroot
# OUTDIR/mnt, refuses a name that is already in use, and exports its pools
# at the end. Touches nothing else.
#
#   crates/zfs/tests/zfs-fixture.sh OUTDIR
#   DS_ZFS_FIXTURE=OUTDIR cargo test -p drivesalvage-zfs --test oracle
#
# Writes OUTDIR/pools.tsv (pool, parity, member files), files.tsv (dataset
# or snapshot, path, SHA-256 of every regular file as OpenZFS reads it) and
# zvols.tsv (volume, SHA-256 of the volume's contents).
set -euo pipefail
out=$(realpath -m "${1:?usage: $0 OUTDIR}")
px=${DS_ZFS_POOL_PREFIX:-dstest-fx}
case $px in
  dstest-*) ;;
  *) echo "zfs-fixture: the pool prefix must start with dstest-" >&2; exit 2 ;;
esac
mkdir -p "$out/mnt"
cd "$out"
mnt=$out/mnt
pools=()
cleanup() {
  for p in "${pools[@]}"; do sudo zpool export "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
rm -f pools.tsv files.tsv zvols.tsv ./*.img

# The files: random and compressible data, a sparse file, a folder big
# enough for a fat ZAP, deep paths, links and non-ASCII names.
rm -rf src
mkdir -p src/many src/deep/a/b/c/d src/big src/unicode src/wide
for i in $(seq -w 0 59); do
  head -c $(( (10#$i * 7919) % 70000 )) /dev/urandom >"src/many/f$i.bin"
done
head -c 400000 < <(yes "compressible text for every compression function") >src/text.txt
head -c 5000000 /dev/urandom >src/big/random.bin
truncate -s 3M src/big/sparse.bin
head -c 4096 /dev/urandom | dd of=src/big/sparse.bin bs=4096 seek=300 conv=notrunc status=none
head -c 1234 /dev/urandom >src/deep/a/b/c/d/leaf.txt
head -c 5000 /dev/urandom >"src/unicode/blåbær ✓.txt"
for i in $(seq 1 2100); do echo "$i" >"src/wide/entry-$i"; done
ln -s ../../many/f01.bin src/deep/a/link
ln src/many/f02.bin src/deep/hard.bin

mk() { # short-name parity image-MiB ashift vdev-type count
  local name=$px-$1 np=$2 mib=$3 ash=$4 kind=$5 n=$6 files=() i f
  if sudo zpool list -H -o name "$name" >/dev/null 2>&1; then
    echo "zfs-fixture: a pool named $name is already imported" >&2
    exit 1
  fi
  for i in $(seq 0 $((n - 1))); do
    f=$out/$1-$i.img
    truncate -s "${mib}M" "$f"
    files+=("$f")
  done
  # shellcheck disable=SC2086 # an empty vdev type is no word
  sudo zpool create -o cachefile=none -o ashift="$ash" -O xattr=sa \
    -R "$mnt" "$name" $kind "${files[@]}"
  pools+=("$name")
  printf '%s\t%s\t%s\n' "$name" "$np" "$(IFS=,; echo "${files[*]}")" >>pools.tsv
}

record() { # dataset [recorded-as]
  local ds=$1 as=${2:-$1} h p
  (cd "$mnt/$ds" && sudo find . -xdev -type f -print0 | sort -z | xargs -0 -r sudo sha256sum) |
    while read -r h p; do printf '%s\t%s\t%s\n' "$as" "${p#.}" "$h"; done >>files.tsv
}

ds() { # dataset options...
  local d=$1
  shift
  sudo zfs create "$@" "$d"
}

# Single disk: every compression and checksum, large dnodes, a snapshot, a
# volume.
mk single 0 512 9 "" 1
p=$px-single
sudo cp -a src/. "$mnt/$p/"
ds "$p/lzjb" -o compression=lzjb
ds "$p/gzip" -o compression=gzip-6 -o checksum=sha256
ds "$p/zstd" -o compression=zstd -o checksum=blake3
ds "$p/zle" -o compression=zle -o checksum=sha512
ds "$p/off" -o compression=off -o checksum=fletcher2 -o recordsize=16k
ds "$p/bigdn" -o dnodesize=auto -o compression=zstd-19
ds "$p/nested"
ds "$p/nested/child" -o compression=lz4
for d in lzjb gzip zstd zle off bigdn nested/child; do
  sudo cp -a src/many src/text.txt src/big src/unicode "$mnt/$p/$d/"
done
sudo cp -a src/wide "$mnt/$p/bigdn/"
sudo zpool sync "$p"
record "$p/lzjb" "$p/lzjb@s1"
sudo zfs snapshot "$p/lzjb@s1"
echo "changed after the snapshot" | sudo tee -a "$mnt/$p/lzjb/text.txt" >/dev/null
sudo rm "$mnt/$p/lzjb/many/f05.bin"
sudo zfs create -V 32M -o volblocksize=16k -o compression=lz4 "$p/vol"
for _ in $(seq 100); do [ -b "/dev/zvol/$p/vol" ] && break; sleep 0.2; done
sudo dd if=src/big/random.bin of="/dev/zvol/$p/vol" bs=1M seek=4 conv=fsync status=none
printf '%s\t%s\n' "$p/vol" "$(sudo sha256sum "/dev/zvol/$p/vol" | cut -d' ' -f1)" >>zvols.tsv
for d in "" /lzjb /gzip /zstd /zle /off /bigdn /nested/child; do record "$p$d"; done

# Mirror and RAID-Z: the same files, 1 MiB records and lz4.
mk mirror 1 256 9 mirror 2
mk rz1 1 256 12 raidz1 3
mk rz2 2 256 9 raidz2 4
mk rz3 3 256 9 raidz3 5
for s in mirror rz1 rz2 rz3; do
  p=$px-$s
  sudo cp -a src/many src/text.txt src/big "$mnt/$p/"
  ds "$p/raw" -o recordsize=1M -o compression=off
  sudo cp -a src/big "$mnt/$p/raw/"
  sudo zpool sync "$p"
  record "$p"
  record "$p/raw"
done

# Gang blocks: a small pool fragmented by 64 KiB files, then 16 MiB records
# that no 16 MiB metaslab can hold in one piece any more.
mk gang 0 128 9 "" 1
p=$px-gang
sudo zfs set compression=off "$p"
sudo mkdir "$mnt/$p/frag"
# shellcheck disable=SC2016 # expanded by the inner shell
sudo bash -c 'i=0; while head -c 65536 /dev/urandom >"$1/f$i" 2>/dev/null; do
  i=$((i + 1)); [ $i -gt 3000 ] && break; done; true' _ "$mnt/$p/frag"
sudo zpool sync "$p"
sudo find "$mnt/$p/frag" -name 'f*[02468]' -delete
sudo zpool sync "$p"
sudo zfs create -o recordsize=16M "$p/huge"
avail=$(sudo zfs get -Hp -o value available "$p")
# shellcheck disable=SC2016
sudo bash -c 'head -c "$1" /dev/urandom >"$2"' _ $((avail * 7 / 10)) "$mnt/$p/huge/big.bin" 2>/dev/null || true
sudo zpool sync "$p"
record "$p"
record "$p/huge"

for p in "${pools[@]}"; do sudo zpool export "$p"; done
pools=()
sudo chown "$(id -u):$(id -g)" ./*.img
echo "zfs-fixture: pools in $out"
