#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make VeraCrypt volumes with the official VeraCrypt console (1.26; run as a
# black box) in many PRF / cipher / PIM configurations plus an outer volume
# with a hidden volume, mount each without a file system to dump what
# VeraCrypt decrypts it to, for tests/vera_oracle.rs. Needs veracrypt
# (console build), mkfs.vfat and sudo; touches only the files it creates in
# OUTDIR and VeraCrypt slot 7. The passwords are test passwords.
#
#   crates/unlock/tests/vera-oracle-fixture.sh OUTDIR
#   DS_VERA_FIXTURE=OUTDIR cargo test -p drivesalvage-unlock --test vera_oracle
#
# Per volume NAME: NAME.hc, NAME.key (password), NAME.pim, NAME.plain (the
# decrypted data area as VeraCrypt's dm-crypt mapping gives it).
set -euo pipefail
out=${1:?usage: $0 OUTDIR}
mkdir -p "$out"
cd "$out"
vc() { veracrypt --text --non-interactive "$@"; }
cleanup() { sudo veracrypt --text --non-interactive -d --slot=7 2>/dev/null || true; }
trap cleanup EXIT

# dump NAME VOLUME PASSWORD PIM: mount without a file system, copy the
# decrypted device, dismount.
dump() {
  local name=$1 vol=$2 pw=$3 pim=$4
  sudo veracrypt --text --non-interactive --mount "$vol" --password="$pw" --pim="$pim" \
    --keyfiles="" --protect-hidden=no --filesystem=none --slot=7 >/dev/null
  # The kernel's dm-crypt for its ciphers, a FUSE-backed loop device for the
  # others (Kuznyechik, Camellia cascades): ask VeraCrypt which.
  local dev
  dev=$(sudo veracrypt --text -l --slot=7 | awk '{print $3}')
  sudo dd if="$dev" of="$name.plain" bs=1M status=none
  sudo chown "$(id -u)" "$name.plain"
  sudo veracrypt --text --non-interactive -d --slot=7
  printf '%s' "$pw" >"$name.key"
  echo "$pim" >"$name.pim"
}

# make NAME ENCRYPTION HASH PIM [SIZE]
make() {
  local name=$1 enc=$2 hash=$3 pim=$4 size=${5:-4M}
  local pw="oracle password for $name"
  rm -f "$name".*
  vc --create "$name.hc" --size="$size" --password="$pw" --encryption="$enc" --hash="$hash" \
    --filesystem=FAT --volume-type=normal --pim="$pim" --keyfiles="" \
    --random-source=/dev/urandom >/dev/null
  dump "$name" "$name.hc" "$pw" "$pim"
  echo "made $name: $enc $hash pim $pim"
}

make vc-aes-sha512 AES sha512 0
make vc-serpent-sha256 Serpent sha256 0
make vc-twofish-whirlpool Twofish whirlpool 0
make vc-camellia-blake2s Camellia blake2s 0
make vc-kuznyechik-streebog Kuznyechik streebog 0
make vc-aes-twofish-serpent AES-Twofish-Serpent sha512 0
make vc-serpent-twofish-aes Serpent-Twofish-AES sha256 0
make vc-camellia-kuznyechik Camellia-Kuznyechik blake2s 0
make vc-kuz-serpent-camellia Kuznyechik-Serpent-Camellia whirlpool 0
make vc-twofish-serpent Twofish-Serpent sha512 0
make vc-pim7 AES sha512 7
if vc --create probe.hc --size=1M --password="oracle password probe argon" --encryption=AES \
    --hash=argon2 --filesystem=none --volume-type=normal --pim=1 --keyfiles="" \
    --random-source=/dev/urandom >/dev/null 2>&1; then
  rm -f probe.hc
  make vc-argon2-pim1 AES argon2 1
else
  rm -f probe.hc
  echo "this VeraCrypt has no Argon2id: skipped"
fi

# An outer volume with a hidden volume inside.
name=vc-outer
rm -f "$name".* vc-hidden.*
vc --create "$name.hc" --size=8M --password="oracle outer password" --encryption=AES \
  --hash=sha512 --filesystem=FAT --volume-type=normal --pim=0 --keyfiles="" \
  --random-source=/dev/urandom >/dev/null
vc --create "$name.hc" --size=2M --password="oracle hidden password" --encryption=Serpent-AES \
  --hash=sha256 --filesystem=FAT --volume-type=hidden --pim=0 --keyfiles="" \
  --random-source=/dev/urandom >/dev/null
dump vc-outer "$name.hc" "oracle outer password" 0
dump vc-hidden "$name.hc" "oracle hidden password" 0
ln -sf vc-outer.hc vc-hidden.hc
echo "made vc-outer + vc-hidden"
veracrypt --text --version >version.txt
echo "fixture ready in $out"
