#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Black-box oracle test of `drivesalvage disk` against volumes made by the
# real tools: dosfstools (mkfs.fat), mtools (mcopy/mmd/mdel), exfatprogs
# (mkfs.exfat) with the kernel exfat driver (loop mount) to fill exFAT volumes, util-linux sfdisk and
# gdisk's sgdisk for partition tables. Only the tools' behaviour is used; none
# of their code was read.
#
# Usage: crates/diskfs/tests/oracle.sh /path/to/drivesalvage
# Needs: mkfs.fat mcopy mmd mdel mkfs.exfat sudo (loop mount of exFAT,
# only on image files in a private scratch directory) sfdisk sgdisk
# sha256sum. Skips the parts whose tools are missing. Exit 1 on a mismatch.
set -euo pipefail
DS=${1:?usage: oracle.sh /path/to/drivesalvage}
DS=$(realpath "$DS")
export LANG=C.UTF-8 LC_ALL=C.UTF-8 MTOOLS_SKIP_CHECK=1
W=$(mktemp -d "${TMPDIR:-/tmp}/ds-diskfs-oracle-XXXXXX")
MNT="$W/mnt"
cleanup() {
  if mountpoint -q "$MNT" 2>/dev/null; then sudo umount "$MNT" || true; fi
  rm -rf "$W"
}
trap cleanup EXIT
cd "$W"
fail=0
pass=0
ok() { echo "PASS: $*"; pass=$((pass + 1)); }
bad() { echo "FAIL: $*"; fail=$((fail + 1)); }
have() { command -v "$1" >/dev/null 2>&1; }

# Deterministic content: name-seeded bytes of a given size.
mkdata() { # path size seed
  mkdir -p "$(dirname "$1")"
  { openssl enc -aes-128-ctr -nosalt -pass "pass:$3" -pbkdf2 -in /dev/zero 2>/dev/null |
    head -c "$2" >"$1"; } || true
}

# A source tree: LFN and Unicode names, a deep tree, many files.
mktree() { # dir nfiles maxsize
  local d=$1 n=$2 max=$3 i
  for ((i = 0; i < n; i++)); do
    case $((i % 5)) in
      0) f="$d/DCIM/100CANON/IMG_$(printf %04d "$i").JPG" ;;
      1) f="$d/Ferien 2024/Strand mit Möwe – Bild $i.jpeg" ;;
      2) f="$d/日本語/写真 $i.png" ;;
      3) f="$d/notes/a rather long file name number $i with spaces.txt" ;;
      4) f="$d/x$i.bin" ;;
    esac
    mkdata "$f" $(((i * 7919) % max)) "t$i"
  done
  local deep="$d/deep"
  for ((i = 0; i < 25; i++)); do deep="$deep/level $i"; done
  mkdata "$deep/bottom.txt" 1234 deep
}

# sha256 of every file under a directory, relative paths, sorted.
sums() { (cd "$1" && find . -type f ! -name '*.damage.json' ! -name '*.recovery.json' -print0 |
  sort -z | xargs -0 -r sha256sum); }

# Every file of tree $1 is in $2 with the same content.
contains() { # expected actual label
  local miss
  miss=$(comm -23 <(sums "$1" | sort) <(sums "$2" | sort) | head -5)
  if [[ -z $miss ]]; then
    ok "$3 ($(sums "$1" | wc -l) files byte-identical)"
  else
    bad "$3: missing or different: $miss"
  fi
}

# A mapfile for IMG with the byte ranges "start:len" ... unreadable.
mapfile() { # img out ranges...
  local img=$1 out=$2 size pos=0 s l
  size=$(stat -c %s "$img")
  shift 2
  { echo "# oracle"; echo "0x0 + 1"
    for r in "$@"; do
      s=${r%:*}; l=${r#*:}
      (( s > pos )) && printf '0x%X 0x%X +\n' "$pos" $((s - pos))
      printf '0x%X 0x%X -\n' "$s" "$l"
      pos=$((s + l))
    done
    (( size > pos )) && printf '0x%X 0x%X +\n' "$pos" $((size - pos))
  } >"$out"
}

fat_case() { # bits size_kib nfiles maxsize
  local bits=$1 kib=$2 n=$3 max=$4 img="fat$1.img" src="src$1"
  rm -rf "$src" "$img"
  mkfs.fat -F "$bits" -n "ORACLE$bits" -C "$img" "$kib" >/dev/null
  mktree "$src" "$n" "$max"
  mcopy -s -i "$img" "$src"/* ::/
  # Fragmentation: 20 small files, every other one deleted, then a big one.
  mmd -i "$img" ::/frag
  local i
  for ((i = 0; i < 20; i++)); do
    mkdata "frag$bits/f$i" 5000 "f$bits$i"
    mcopy -i "$img" "frag$bits/f$i" "::/frag/f$i"
  done
  for ((i = 0; i < 20; i += 2)); do mdel -i "$img" "::/frag/f$i"; rm "frag$bits/f$i"; done
  mkdata "frag$bits/big fragmented.bin" 60000 "big$bits"
  mcopy -i "$img" "frag$bits/big fragmented.bin" "::/frag/big fragmented.bin"
  mkdir -p "$src/frag" && cp "frag$bits"/* "$src/frag/"
  # Deleted files (nothing written after them).
  mkdir -p "del$bits/gone"
  mmd -i "$img" ::/gone
  for f in "Lost holiday photo.jpg" "PLAIN.TXT" "Ünïcödé name.mov"; do
    mkdata "del$bits/gone/$f" 30000 "d$bits$f"
    mcopy -i "$img" "del$bits/gone/$f" "::/gone/$f"
  done
  for f in "Lost holiday photo.jpg" "PLAIN.TXT" "Ünïcödé name.mov"; do mdel -i "$img" "::/gone/$f"; done
  # Oracle: what mtools itself lists.
  local listed
  listed=$(mdir -/ -b -i "$img" :: | grep -vc '/$' || true)
  # Read back.
  rm -rf "out$bits"
  "$DS" disk extract "$img" --progress none -o "out$bits" --deleted --json >"x$bits.json" ||
    { bad "FAT$bits extract exited $?"; return; }
  contains "$src" "out$bits" "FAT$bits live files vs mcopy sources"
  local got
  got=$("$DS" disk files "$img" --json | grep -c '"kind": "file"' || true)
  [[ $got -ge $(sums "$src" | wc -l) ]] && ok "FAT$bits lists $got files (mtools lists $listed entries)" ||
    bad "FAT$bits lists $got files, sources have $(sums "$src" | wc -l)"
  # Deleted: "PLAIN.TXT" has no long name, its first letter is lost.
  mv "del$bits/gone/PLAIN.TXT" "del$bits/gone/_LAIN.TXT"
  contains "del$bits" "out$bits/_deleted" "FAT$bits deleted files recovered"
  # Damage 1: the whole first FAT unreadable.
  local rsv fatsz bps
  bps=$(od -An -tu2 -j11 -N2 "$img" | tr -d ' ')
  rsv=$(od -An -tu2 -j14 -N2 "$img" | tr -d ' ')
  fatsz=$(od -An -tu2 -j22 -N2 "$img" | tr -d ' ')
  [[ $fatsz == 0 ]] && fatsz=$(od -An -tu4 -j36 -N4 "$img" | tr -d ' ')
  mapfile "$img" "fat$bits.map" "$((rsv * bps)):$((fatsz * bps))"
  rm -rf "outf$bits"
  "$DS" disk extract "$img" --map "fat$bits.map" --progress none -o "outf$bits" >/dev/null || true
  contains "$src" "outf$bits" "FAT$bits with FAT #1 unreadable (read via FAT #2)"
  # Damage 2 (FAT32): the boot sector zeroed: the backup boot sector.
  if [[ $bits == 32 ]]; then
    cp "$img" z.img
    dd if=/dev/zero of=z.img bs=512 count=1 conv=notrunc status=none
    rm -rf outz
    "$DS" disk extract z.img --progress none -o outz --no-map >/dev/null || true
    contains "$src" outz "FAT32 with the boot sector zeroed (backup boot sector)"
    rm -f z.img
  fi
  # Overwritten: delete a file, then write over its clusters. The new file
  # goes into another directory, as mtools reuses the freed directory slot.
  mkdata ow1 40000 "ow$bits"
  mmd -i "$img" ::/owdir
  mcopy -i "$img" ow1 "::/overwritten one.bin"
  mdel -i "$img" "::/overwritten one.bin"
  mkdata ow2 40000 "ow2$bits"
  mcopy -i "$img" ow2 ::/owdir/ow2.bin
  local rating
  rating=$("$DS" disk files "$img" --deleted --json --no-map |
    jq -r '[.. | objects | select(.path? == "/overwritten one.bin" and .deleted? == true) | .recovery] | first // ""' || true)
  # mtools on FAT32 follows the FSInfo next-free hint and may leave the old
  # clusters alone: then the file must come back whole and rated good.
  if [[ $rating == good ]]; then
    rm -rf "ow$bits.out"
    "$DS" disk extract "$img" --progress none --no-map --deleted -o "ow$bits.out" >/dev/null || true
    cmp -s ow1 "ow$bits.out/_deleted/overwritten one.bin" &&
      ok "FAT$bits deleted file whose clusters were not reused rated good, byte-identical" ||
      bad "FAT$bits deleted file rated good but its bytes differ"
  else
    [[ $rating == poor || $rating == partial ]] && ok "FAT$bits overwritten deleted file rated $rating" ||
      bad "FAT$bits overwritten deleted file rated '$rating'"
  fi
}

if have mkfs.fat && have mcopy; then
  echo "== mtools $(mtools --version | head -1 | awk '{print $NF}'), dosfstools $(dpkg-query -W -f '${Version}' dosfstools 2>/dev/null || echo '?')"
  fat_case 12 4000 60 20000
  fat_case 16 60000 400 200000
  fat_case 32 300000 600 400000
else
  echo "SKIP: FAT (mkfs.fat / mtools missing)"
fi

# Partition tables.
if have sfdisk && have sgdisk && have mkfs.fat && have mcopy; then
  echo "== sfdisk $(sfdisk --version | awk '{print $NF}'), sgdisk $(sgdisk --version | head -1 | awk '{print $NF}')"
  truncate -s 300M mbr.img
  printf 'label: dos\n2048,81920,c\n,40960,6\n,,5\n,40960,6\n,40960,c\n' | sfdisk -q mbr.img
  starts=$(sfdisk -J mbr.img | grep -o '"start": *[0-9]*' | grep -o '[0-9]*$' | tr '\n' ' ')
  for s in $(sfdisk -J mbr.img | tr -d '\n ' | grep -o '"start":[0-9]*,"size":[0-9]*,"type":"[0-9a-f]*"' |
    grep -v '"type":"5"' | sed 's/"start":\([0-9]*\),"size":\([0-9]*\).*/\1:\2/'); do
    mkfs.fat -F 16 --offset "${s%:*}" mbr.img $((${s#*:} / 2)) >/dev/null 2>&1 ||
      mkfs.fat -F 32 --offset "${s%:*}" mbr.img $((${s#*:} / 2)) >/dev/null
    mkdata "p${s%:*}.bin" 12345 "p${s%:*}"
    mcopy -i "mbr.img@@$((${s%:*} * 512))" "p${s%:*}.bin" ::/hello.bin
  done
  got=$("$DS" disk parts mbr.img --json | grep -o '"offset": *[0-9]*' | grep -o '[0-9]*$' |
    while read -r o; do echo $((o / 512)); done | tr '\n' ' ')
  want=$(for s in $starts; do echo "$s"; done | while read -r s; do
    sfdisk -J mbr.img | tr -d '\n ' | grep -q "\"start\":$s,[^}]*\"type\":\"5\"" || echo "$s"; done | sort -n | tr '\n' ' ')
  [[ $got == "$want" ]] && ok "MBR with logical partitions: starts $got match sfdisk" ||
    bad "MBR partition starts: got '$got', sfdisk says '$want'"
  "$DS" disk info mbr.img >/dev/null && ok "disk info over 4 MBR volumes" || bad "disk info on mbr.img"
  # Wipe the MBR (the extended partition, and with it every logical one, is
  # gone too): --search finds the volumes.
  dd if=/dev/zero of=mbr.img bs=512 count=1 conv=notrunc status=none
  "$DS" disk parts mbr.img >/dev/null 2>&1 && bad "wiped MBR still lists partitions" ||
    ok "wiped MBR: no partition table"
  found=$("$DS" disk parts mbr.img --search --json | grep -o '"offset": *[0-9]*' |
    grep -o '[0-9]*$' | while read -r o; do echo $((o / 512)); done | tr '\n' ' ')
  [[ $found == "$want" ]] && ok "wiped MBR: --search finds the volumes at $found" ||
    bad "wiped MBR: --search found '$found', want '$want'"
  # GPT.
  truncate -s 200M gpt.img
  sgdisk -o -n 1:2048:+60M -t 1:0700 -c 1:Photos -n 2:0:+40M -t 2:8300 gpt.img >/dev/null
  mkfs.fat -F 32 --offset 2048 gpt.img $((60 * 1024)) >/dev/null
  mkdata g.bin 77777 gpt
  mcopy -i gpt.img@@1M g.bin ::/g.bin
  first2=$(sgdisk -i 2 gpt.img | awk '/First sector/ {print $3}')
  v=$("$DS" disk parts gpt.img --json | tr -d '\n ')
  [[ $v == *'"scheme":"gpt"'* && $v == *'"name":"Photos"'* && $v == *"\"offset\":$((first2 * 512))"* ]] &&
    ok "GPT: names, types and starts match sgdisk" || bad "GPT: $v"
  dd if=/dev/zero of=gpt.img bs=512 seek=1 count=1 conv=notrunc status=none
  v=$("$DS" disk parts gpt.img --json | tr -d '\n ')
  [[ $v == *'"scheme":"gpt"'* && $v == *'backupGPT'* ]] && ok "GPT: primary header zeroed, backup used" ||
    bad "GPT backup: $v"
  rm -rf og && "$DS" disk extract gpt.img --progress none -o og --partition 1 >/dev/null &&
    cmp -s og/g.bin g.bin && ok "GPT: file in partition 1 byte-identical" || bad "GPT extract"
else
  echo "SKIP: partition tables (sfdisk / sgdisk / mtools missing)"
fi

# exFAT, filled through the kernel exfat driver on a loop device (own image).
if have mkfs.exfat && sudo -n true 2>/dev/null; then
  echo "== exfatprogs $(mkfs.exfat -V | head -1 | awk '{print $NF}'), kernel exfat $(uname -r)"
  truncate -s 256M ex.img
  mkfs.exfat -L Kamera -c 4K ex.img >/dev/null
  mkdir -p "$MNT"
  sudo mount -t exfat -o "loop,uid=$(id -u),gid=$(id -g)" ex.img "$MNT"
  mktree srcx 400 300000
  cp -r srcx/. "$MNT/"
  mkdir -p "$MNT/frag" fragx
  for ((i = 0; i < 20; i++)); do mkdata "fragx/f$i" 9000 "xf$i"; cp "fragx/f$i" "$MNT/frag/"; sync; done
  for ((i = 0; i < 20; i += 2)); do rm "$MNT/frag/f$i" "fragx/f$i"; done
  sync
  mkdata "fragx/big fragmented.bin" 70000 xbig
  cp "fragx/big fragmented.bin" "$MNT/frag/"
  cp -r fragx srcx/frag
  mkdir -p delx/gone "$MNT/gone"
  for f in "Lost holiday photo.jpg" "Video ünïcödé.mov"; do
    mkdata "delx/gone/$f" 50000 "xd$f"; cp "delx/gone/$f" "$MNT/gone/"
  done
  sync
  rm "$MNT/gone/"*
  sync
  sudo umount "$MNT"
  rm -rf outx
  "$DS" disk extract ex.img --progress none -o outx --deleted >/dev/null || bad "exFAT extract exited $?"
  contains srcx outx "exFAT live files vs kernel exfat copies"
  contains delx outx/_deleted "exFAT deleted files recovered"
  # Main boot region zeroed: the backup boot region.
  dd if=/dev/zero of=ex.img bs=512 count=12 conv=notrunc status=none
  rm -rf outx2
  "$DS" disk extract ex.img --progress none -o outx2 >/dev/null || true
  contains srcx outx2 "exFAT with the main boot region zeroed (backup boot region)"
else
  echo "SKIP: exFAT (mkfs.exfat / sudo missing)"
fi

echo "== oracle: $pass passed, $fail failed"
((fail == 0))
