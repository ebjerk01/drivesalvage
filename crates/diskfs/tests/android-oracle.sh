#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make EROFS and F2FS images with the real tools (black-box oracles) from a
# generated file tree, for tests/android_oracle.rs:
#   crates/diskfs/tests/android-oracle.sh OUTDIR
#   DS_ANDROID_ORACLE=OUTDIR cargo test -p drivesalvage-diskfs --test android_oracle
# Needs mkfs.erofs (erofs-utils), mkfs.f2fs and sload.f2fs (f2fs-tools).
# With DS_ORACLE_KERNEL=1 (and sudo) it also writes an F2FS image through
# the kernel (loop mount under OUTDIR/mnt).
set -euo pipefail
out=${1:?usage: android-oracle.sh OUTDIR}
mkdir -p "$out"
src="$out/src"
rm -rf "$src"
mkdir -p "$src/dir/sub/deeper" "$src/many" "$src/empty-dir"
# Deterministic pseudo-random bytes (incompressible) and text (compressible).
rnd() { openssl enc -aes-128-ctr -pass pass:"$2" -nosalt -pbkdf2 < /dev/zero 2>/dev/null | head -c "$1" || true; }
txt() { yes "line $2 of generated text for the android oracle" | head -c "$1" || true; }
: > "$src/zero-bytes"
printf 'x' > "$src/one-byte"
txt 100 a > "$src/small.txt"
for n in 4095 4096 4097 65535 65537; do rnd $n s$n > "$src/rnd-$n.bin"; txt $n t$n > "$src/txt-$n.txt"; done
rnd $((3 * 1024 * 1024 + 123)) big > "$src/dir/big-random.bin"
txt $((5 * 1024 * 1024 + 7)) big > "$src/dir/big-text.txt"
( rnd 100000 m1; txt 200000 m2; rnd 50000 m3 ) > "$src/dir/sub/mixed.bin"
txt 3000 deep > "$src/dir/sub/deeper/note.txt"
for i in $(seq 1 300); do txt $((i * 37)) "f$i" > "$src/many/file-with-a-longish-name-$i.txt"; done
printf 'long name' > "$src/dir/$(printf 'n%.0s' $(seq 1 200)).txt"
ln -s small.txt "$src/link-to-small"
ln -s dir/sub/deeper "$src/link-to-dir"
truncate -s 2M "$src/sparse.bin"; printf 'end' >> "$src/sparse.bin"

mk_erofs() { local name=$1; shift; rm -f "$out/$name.img"; mkfs.erofs -T 1700000000 "$@" "$out/$name.img" "$src" >/dev/null; }
mk_erofs erofs-plain
mk_erofs erofs-lz4 -zlz4
mk_erofs erofs-lz4hc -zlz4hc
mk_erofs erofs-lz4-legacy -zlz4 -Elegacy-compress
mk_erofs erofs-lz4hc-big -zlz4hc -C65536
mk_erofs erofs-lzma -zlzma
mk_erofs erofs-deflate -zdeflate
mk_erofs erofs-chunked --chunksize=8192
mk_erofs erofs-1k -b1024

rm -f "$out/f2fs-sload.img"
truncate -s 256M "$out/f2fs-sload.img"
mkfs.f2fs -q -f -l dsdroid "$out/f2fs-sload.img"
sload.f2fs -f "$src" "$out/f2fs-sload.img" >/dev/null || true

# Feature-rich F2FS is written by the kernel only: sload.f2fs 1.16 wrote a
# wrong byte into a large file with these features (the kernel read the same
# wrong byte back), so it is no oracle for them.
rm -f "$out/f2fs-extra.img"
if [[ ${DS_ORACLE_KERNEL:-0} == 1 ]]; then
  mkdir -p "$out/mnt"
  for v in kernel extra; do
    rm -f "$out/f2fs-$v.img"
    truncate -s 256M "$out/f2fs-$v.img"
    if [[ $v == extra ]]; then
      mkfs.f2fs -q -f -l dsextra -O extra_attr,inode_checksum,flexible_inline_xattr,inode_crtime "$out/f2fs-$v.img"
    else
      mkfs.f2fs -q -f -l dskernel "$out/f2fs-$v.img"
    fi
    sudo mount -o loop "$out/f2fs-$v.img" "$out/mnt"
    sudo cp -a "$src/." "$out/mnt/"
    sudo umount "$out/mnt"
  done
fi
echo "android-oracle: images in $out"
