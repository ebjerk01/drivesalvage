#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Black-box oracle for `drivesalvage raid`: mdadm builds arrays on loop
# devices over scratch files, random data is written through the kernel's md
# driver, the array is stopped, and drivesalvage must give back the same bytes
# from the member files: whole, with one member missing, and (RAID-6) with two.
#
#   sudo -v; scripts/raid-oracle.sh /path/to/drivesalvage SCRATCH_DIR [FILTER]
#
# Needs mdadm, losetup and sudo. Arrays are named dstest-oracle-*; only loop
# devices this script attached are touched. mdadm is run as a black box only.
set -euo pipefail
bin=${1:?drivesalvage binary}
scratch=${2:?scratch dir}
filter=${3:-}
mkdir -p "$scratch"
cd "$scratch"
size=${DS_ORACLE_MEMBER_MB:-24}
pass=0
fail=0
loops=()

cleanup() {
  sudo mdadm --stop /dev/md/dstest-oracle >/dev/null 2>&1 || true
  for l in "${loops[@]}"; do sudo losetup -d "$l" 2>/dev/null || true; done
  loops=()
}
trap cleanup EXIT

# run NAME N MDADM-ARGS...
run() {
  local name=$1 n=$2; shift 2
  if [[ -n $filter && $name != *$filter* ]]; then return; fi
  rm -f m*.img out*.img out*.img.map
  local i devs=()
  for ((i = 0; i < n; i++)); do
    truncate -s "${size}M" "m$i.img"
    local l; l=$(sudo losetup -f --show "m$i.img")
    loops+=("$l"); devs+=("$l")
  done
  if ! sudo mdadm --create /dev/md/dstest-oracle --run --quiet --assume-clean \
      --raid-devices="$n" "$@" "${devs[@]}" >/dev/null 2>err.txt; then
    echo "SKIP $name: mdadm refused: $(head -1 err.txt)"; cleanup; return
  fi
  local md; md=$(readlink -f /dev/md/dstest-oracle)
  sudo dd if=/dev/urandom of="$md" bs=1M status=none 2>/dev/null || true
  sync
  local want; want=$(sudo sha256sum "$md" | cut -d' ' -f1)
  cleanup
  sudo chown "$(id -u)" m*.img
  local imgs=(); for ((i = 0; i < n; i++)); do imgs+=("m$i.img"); done
  check "$name whole" "$want" "${imgs[@]}"
  # One member missing (the second), and for RAID-6/10 two.
  case " $* " in
    *" --level=0 "*|*" --level=linear "*) ;;
    *)
      check "$name without m1" "$want" "${imgs[@]:0:1}" "${imgs[@]:2}"
      if [[ " $* " == *" --level=6 "* ]]; then
        check "$name without m0,m2" "$want" "${imgs[@]:1:1}" "${imgs[@]:3}"
      fi
      ;;
  esac
}

check() {
  local what=$1 want=$2; shift 2
  rm -f out.img out.img.map
  if ! "$bin" raid assemble "$@" -o out.img --progress none >log.txt 2>&1; then
    echo "FAIL $what: $(tail -2 log.txt | tr '\n' ' ')"; fail=$((fail + 1)); return
  fi
  local got; got=$(sha256sum out.img | cut -d' ' -f1)
  if [[ $got == "$want" ]]; then
    echo "ok   $what"; pass=$((pass + 1))
  else
    echo "FAIL $what: $(stat -c %s out.img) bytes, sha256 differs"; fail=$((fail + 1))
  fi
}

for md in 0.90 1.0 1.1 1.2; do
  run "raid5-ls-$md" 4 --level=5 --layout=left-symmetric --chunk=64 --metadata=$md
done
for lay in left-asymmetric right-asymmetric right-symmetric parity-first parity-last; do
  run "raid5-$lay" 4 --level=5 --layout=$lay --chunk=32 --metadata=1.2
done
run "raid5-5disk-chunk4k" 5 --level=5 --chunk=4 --metadata=1.2
for lay in left-symmetric left-asymmetric right-symmetric right-asymmetric parity-first parity-last \
    left-symmetric-6 right-asymmetric-6 parity-first-6; do
  run "raid6-$lay" 5 --level=6 --layout=$lay --chunk=16 --metadata=1.2
done
run "raid4" 4 --level=4 --chunk=64 --metadata=1.2
run "raid0" 3 --level=0 --chunk=128 --metadata=1.2
run "raid0-0.90" 3 --level=0 --chunk=64 --metadata=0.90
run "raid1" 3 --level=1 --metadata=1.2
run "linear" 3 --level=linear --metadata=1.2
for lay in n2 f2 o2 n3; do
  run "raid10-$lay" 4 --level=10 --layout=$lay --chunk=32 --metadata=1.2
done
run "raid10-n2-5disk" 5 --level=10 --layout=n2 --chunk=64 --metadata=1.2
rm -f m*.img out*.img out*.img.map log.txt err.txt
echo "raid oracle: $pass passed, $fail failed"
((fail == 0))
