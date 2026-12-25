#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Fetch cryptsetup's public BitLocker test images (volumes made by Windows,
# with their passwords, recovery passwords, .BEK startup keys and the SHA-256
# of each decrypted volume in images.conf) for tests/bitlk_oracle.rs. The
# archive is test data, not source code; it is downloaded, never committed.
# With --check, also activate each image with cryptsetup (a black box,
# needs sudo) and compare the decrypted device's hash with images.conf.
#
#   crates/unlock/tests/bitlk-oracle-fixture.sh OUTDIR [--check]
#   DS_BITLK_FIXTURE=OUTDIR/bitlk-images cargo test -p drivesalvage-unlock --test bitlk_oracle
set -euo pipefail
out=${1:?usage: $0 OUTDIR [--check]}
url=https://gitlab.com/cryptsetup/cryptsetup/-/raw/main/tests/bitlk-images.tar.xz
sum=68bf5669f777668112d497234ebe2166b5feaf0e33b206b095b917f82937bd30
mkdir -p "$out"
cd "$out"
if ! echo "$sum  bitlk-images.tar.xz" | sha256sum -c --quiet 2>/dev/null; then
  curl -fsSL -o bitlk-images.tar.xz "$url"
  echo "$sum  bitlk-images.tar.xz" | sha256sum -c --quiet
fi
rm -rf bitlk-images
tar -xJf bitlk-images.tar.xz
echo "images in $out/bitlk-images"
[ "${2:-}" = --check ] || exit 0

dm=dstest-bitlk-oracle
trap 'sudo cryptsetup close $dm 2>/dev/null || true' EXIT
cd bitlk-images
for img in *.img; do
  name=${img%.img}
  rp=$(awk -v s="[$name]" '$0==s{f=1;next} /^\[/{f=0} f&&/^RP=/{sub(/^RP=/,"");print;exit}' images.conf)
  want=$(awk -v s="[$name]" '$0==s{f=1;next} /^\[/{f=0} f&&/^SHA256SUM=/{sub(/^SHA256SUM=/,"");print;exit}' images.conf)
  [ -n "$rp" ] && [ -n "$want" ] || { echo "$name: skipped (no recovery password or hash)"; continue; }
  printf '%s' "$rp" | sudo cryptsetup open --type bitlk --readonly "$img" "$dm" --key-file -
  got=$(sudo sha256sum "/dev/mapper/$dm" | cut -d' ' -f1)
  sudo cryptsetup close "$dm"
  [ "$got" = "$want" ] && echo "$name: cryptsetup agrees with images.conf" || { echo "$name: MISMATCH"; exit 1; }
done
