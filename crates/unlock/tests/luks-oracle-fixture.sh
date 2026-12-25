#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make LUKS1 and LUKS2 volumes with cryptsetup (run as a black box) in many
# configurations, put an ext4 file system with known files on each through
# the kernel's dm-crypt, and dump the decrypted device, for
# tests/luks_oracle.rs. Needs cryptsetup, mkfs.ext4 and sudo; touches only
# the files it creates in OUTDIR and the dm device dstest-unlock-oracle.
#
#   crates/unlock/tests/luks-oracle-fixture.sh OUTDIR
#   DS_LUKS_FIXTURE=OUTDIR cargo test -p drivesalvage-unlock --test luks_oracle
#
# Per volume NAME: NAME.img (the encrypted volume), NAME.key (its passphrase,
# also used as a key file), NAME.plain (what dm-crypt decrypts it to),
# NAME.conf (the cryptsetup options). OUTDIR/src holds the files.
set -euo pipefail
out=${1:?usage: $0 OUTDIR}
mkdir -p "$out"
cd "$out"
mnt=$(mktemp -d)
dm=dstest-unlock-oracle
cleanup() {
  if mountpoint -q "$mnt"; then sudo umount "$mnt"; fi
  sudo cryptsetup close "$dm" 2>/dev/null || true
  rmdir "$mnt"
}
trap cleanup EXIT

rm -rf src
mkdir -p src/dir/sub
for i in $(seq 0 39); do
  head -c $(( (i * 7919) % 60000 + 1 )) /dev/urandom >"src/dir/file$i.bin"
done
head -c 900000 /dev/urandom >src/big.bin
echo "hello from inside an encrypted volume" >src/dir/sub/hello.txt

# make NAME SIZE_MB CRYPTSETUP-OPTIONS...
make() {
  local name=$1 size=$2; shift 2
  rm -f "$name".*
  printf 'pass-%s' "$name" >"$name.key"
  truncate -s "${size}M" "$name.img"
  cryptsetup luksFormat --batch-mode --key-file "$name.key" "$@" "$name.img"
  sudo cryptsetup open --key-file "$name.key" "$name.img" "$dm"
  sudo mkfs.ext4 -q -F -O ^has_journal,^metadata_csum -b 4096 "/dev/mapper/$dm"
  sudo mount "/dev/mapper/$dm" "$mnt"
  sudo cp -r src/. "$mnt/"
  sudo umount "$mnt"
  sudo dd if="/dev/mapper/$dm" of="$name.plain" bs=1M status=none
  sudo chown "$(id -u)" "$name.plain"
  sudo cryptsetup close "$dm"
  echo "$*" >"$name.conf"
  echo "made $name: $*"
}

fast1=(--pbkdf pbkdf2 --pbkdf-force-iterations 1000)
fast2=(--pbkdf-force-iterations 4 --pbkdf-memory 1024 --pbkdf-parallel 1)
make l1-aes-xts 8 --type luks1 "${fast1[@]}" --cipher aes-xts-plain64 --key-size 512 --hash sha256
make l1-aes-xts256-sha1 8 --type luks1 "${fast1[@]}" --cipher aes-xts-plain64 --key-size 256 --hash sha1
make l1-aes-cbc-essiv 8 --type luks1 "${fast1[@]}" --cipher aes-cbc-essiv:sha256 --key-size 256 --hash sha512
make l1-serpent-xts 8 --type luks1 "${fast1[@]}" --cipher serpent-xts-plain64 --key-size 512 --hash sha256
make l1-twofish-cbc-plain64 8 --type luks1 "${fast1[@]}" --cipher twofish-cbc-plain64 --key-size 256 --hash ripemd160
make l2-argon2id 24 --type luks2 "${fast2[@]}" --pbkdf argon2id --sector-size 512
make l2-argon2i-4k 24 --type luks2 "${fast2[@]}" --pbkdf argon2i --sector-size 4096
make l2-pbkdf2-sha512 24 --type luks2 --sector-size 512 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --hash sha512
make l2-aes-xts256-2k 24 --type luks2 "${fast2[@]}" --pbkdf argon2id --key-size 256 --sector-size 2048
make l2-serpent-cbc-essiv 24 --type luks2 "${fast2[@]}" --pbkdf argon2id --cipher serpent-cbc-essiv:sha256 --key-size 256
make l2-meta64k 6 --type luks2 "${fast2[@]}" --pbkdf argon2id --luks2-metadata-size 64k --luks2-keyslots-size 1m --label oracle
make l2-twofish-xts-4k 24 --type luks2 "${fast2[@]}" --pbkdf argon2id --cipher twofish-xts-plain64 --sector-size 4096

# A second key slot (a key file of random bytes) on one volume.
head -c 64 /dev/urandom >l2-argon2id.key2
cryptsetup luksAddKey --batch-mode "${fast2[@]}" --key-file l2-argon2id.key l2-argon2id.img l2-argon2id.key2
# Black-box facts for the record.
for f in *.img; do cryptsetup luksDump "$f" >"${f%.img}.dump" 2>&1 || true; done
echo "fixture ready in $out"
