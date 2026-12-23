#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Black-box oracle check of `drivesalvage android` against the AOSP host
# tools as packaged by Debian/Ubuntu (android-sdk-libsparse-utils:
# img2simg/simg2img; mkbootimg: mkbootimg/unpack_bootimg), e2fsprogs
# (mke2fs -d, Android-style ext4 features), dtc and cpio. Only generated
# data. The tools are run, never read.
#
# usage: oracle.sh DRIVESALVAGE-BINARY OUTDIR
set -euo pipefail
bin=$(realpath "$1")
key_py=$(dirname "$(realpath "${BASH_SOURCE[0]}")")/fscrypt-test-key.py
out=$2
rm -rf "$out"
mkdir -p "$out"
cd "$out"
fail=0
ok() { echo "PASS $*"; }
bad() { echo "FAIL $*"; fail=1; }
same() { if cmp -s "$1" "$2"; then ok "$3"; else bad "$3 ($1 vs $2)"; fi; }
jq_() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(eval(sys.argv[2]))" "$@"; }

# --- a source tree --------------------------------------------------------
mkdir -p src/app/lib src/etc src/empty
head -c 3000000 /dev/urandom >src/app/lib/big.so
head -c 70000 /dev/urandom >src/app/base.apk
for i in $(seq 1 40); do echo "prop.$i=value $i" >>src/etc/build.prop; done
printf 'x' >src/etc/one-byte
ln -s ../etc/build.prop src/app/link

# --- Android-style ext4 images, raw and sparse ----------------------------
# system-like: no journal, read-only features; userdata-like: journal,
# metadata_csum, encrypt/casefold/project/quota/verity capable.
mke2fs -q -F -t ext4 -b 4096 -L system -O ^has_journal,metadata_csum,64bit \
  -d src system.raw 48M
mke2fs -q -F -t ext4 -b 4096 -L userdata -E encoding=utf8 \
  -O metadata_csum,encrypt,casefold,project,quota,verity -d src userdata.raw 64M
for v in system userdata; do
  img2simg "$v.raw" "$v.simg"
  simg2img "$v.simg" "$v.theirs"
  "$bin" android unsparse "$v.simg" -o "$v.ours" --progress none >/dev/null
  same "$v.raw" "$v.ours" "unsparse $v (vs raw)"
  same "$v.theirs" "$v.ours" "unsparse $v (vs simg2img)"
  "$bin" android extract "$v.simg" -o "x-$v" --progress none >/dev/null || bad "extract $v exit"
  # Extraction skips symlinks by design (discfs extract); lost+found is mke2fs'.
  if diff -r -x lost+found -x link src "x-$v" >/dev/null 2>diff.err && [[ ! -s diff.err ]]; then
    ok "extract $v from the sparse image matches the source tree"
  else
    diff -r -x lost+found -x link src "x-$v" | head -5 || true
    bad "extract $v"
  fi
  "$bin" android info "$v.simg" --json >"$v.json"
  enc=$(jq_ "$v.json" 'd.get("encryption",{}).get("scheme")')
  echo "     $v: encryption scheme reported: $enc"
done
# Sparse with 1 KiB blocks and an appended raw chunk.
img2simg system.raw system-1k.simg 1024
"$bin" android unsparse system-1k.simg -o system-1k.ours --progress none >/dev/null
same system.raw system-1k.ours "unsparse 1 KiB-block sparse image"

# --- boot images v0..v4 and vendor_boot v3/v4 ------------------------------
head -c 200000 /dev/urandom >kernel
printf 'Linux version 5.10.0-oracle (oracle@build) (gcc) #1 SMP PREEMPT\n' >>kernel
head -c 50000 /dev/urandom >>kernel
mkdir -p rd/system/bin rd/dev
printf '#!/system/bin/sh\necho init\n' >rd/init
chmod 755 rd/init
head -c 9000 /dev/urandom >rd/system/bin/tool
(cd rd && find . | LC_ALL=C sort | cpio -o -H newc --quiet) >ramdisk.cpio
gzip -9 -n -c ramdisk.cpio >ramdisk.gz
lz4 -l -9 -q -f ramdisk.cpio ramdisk.lz4
cat >board.dts <<'EOF'
/dts-v1/;
/ { model = "Oracle Board"; compatible = "oracle,board", "oracle,soc"; };
EOF
dtc -q -I dts -O dtb -o board.dtb board.dts
printf 'androidboot.hardware=oracle\n' >bootconfig
for v in 0 1 2 3 4; do
  args=(--header_version "$v" --kernel kernel --cmdline "console=ttyS0 v=$v" --os_version 12.0.0 --os_patch_level 2022-03 -o "boot-v$v.img")
  rd=ramdisk.gz
  case $v in
    0) args+=(--ramdisk ramdisk.gz --board ORACLE0) ;;
    1) args+=(--ramdisk ramdisk.gz --recovery_dtbo board.dtb) ;;
    2) args+=(--ramdisk ramdisk.gz --dtb board.dtb) ;;
    3) rd=ramdisk.lz4; args+=(--ramdisk ramdisk.lz4 --vendor_boot "vendor_boot-v$v.img" --vendor_ramdisk ramdisk.gz --dtb board.dtb --vendor_cmdline "vendor=$v") ;;
    4) rd=ramdisk.lz4; args+=(--ramdisk ramdisk.lz4 --vendor_boot "vendor_boot-v$v.img" --vendor_ramdisk ramdisk.gz --vendor_bootconfig bootconfig --dtb board.dtb --vendor_cmdline "vendor=$v" --ramdisk_type platform --ramdisk_name plat --vendor_ramdisk_fragment ramdisk.gz) ;;
  esac
  mkbootimg "${args[@]}"
  rm -rf "u-$v" "o-$v"
  unpack_bootimg --boot_img "boot-v$v.img" --out "u-$v" >/dev/null
  "$bin" android boot "boot-v$v.img" -o "o-$v" --json >"boot-v$v.json"
  same kernel "o-$v/kernel" "boot v$v kernel"
  same "$rd" "o-$v/ramdisk" "boot v$v ramdisk"
  same "u-$v/kernel" "o-$v/kernel" "boot v$v kernel (vs unpack_bootimg)"
  same rd/init "o-$v/ramdisk-files/init" "boot v$v ramdisk file listing/extraction"
  [[ $v == 2 ]] && same board.dtb "o-$v/dtb" "boot v2 dtb"
  [[ $v == 1 ]] && same board.dtb "o-$v/recovery_dtbo" "boot v1 recovery_dtbo"
  kv=$(jq_ "boot-v$v.json" 'd["boot"].get("kernel_version")')
  [[ $kv == *5.10.0-oracle* ]] && ok "boot v$v kernel version" || bad "boot v$v kernel version: $kv"
  cl=$(jq_ "boot-v$v.json" 'd["boot"]["cmdline"]')
  [[ $cl == "console=ttyS0 v=$v" ]] && ok "boot v$v cmdline" || bad "boot v$v cmdline: $cl"
  if [[ $v -ge 3 ]]; then
    rm -rf "uv-$v" "ov-$v"
    unpack_bootimg --boot_img "vendor_boot-v$v.img" --out "uv-$v" >"uv-$v.txt"
    "$bin" android boot "vendor_boot-v$v.img" -o "ov-$v" --json >"vendor_boot-v$v.json"
    same board.dtb "ov-$v/dtb" "vendor_boot v$v dtb"
    if [[ $v == 3 ]]; then
      same ramdisk.gz "ov-$v/vendor_ramdisk" "vendor_boot v3 ramdisk"
    else
      same bootconfig <(head -c "$(stat -c %s bootconfig)" "ov-$v/bootconfig") "vendor_boot v4 bootconfig"
      n=$(jq_ "vendor_boot-v$v.json" 'len(d["boot"]["vendor_ramdisks"])')
      t=$(sed -n 's/^vendor ramdisk table size: //p' "uv-$v.txt")
      [[ $n == 2 && $((t / 108)) == 2 ]] && ok "vendor_boot v4 ramdisk table ($n entries)" || bad "vendor_boot v4 table: $n (unpack_bootimg: $((t / 108)))"
    fi
    vc=$(jq_ "vendor_boot-v$v.json" 'd["boot"]["cmdline"]')
    [[ $vc == "vendor=$v" ]] && ok "vendor_boot v$v cmdline" || bad "vendor_boot v$v cmdline: $vc"
  fi
done

# --- file-based encryption (needs sudo: loop mount + kernel fscrypt) --------
# drivesalvage must list the encrypted folder's entries as encrypted and
# extract only the plain file.
if [[ ${DS_ORACLE_KERNEL:-0} == 1 ]]; then
  mkdir -p mnt
  for fs in ext4 f2fs; do
    rm -f "fbe-$fs.img"
    truncate -s 64M "fbe-$fs.img"
    if [[ $fs == ext4 ]]; then
      mke2fs -q -F -t ext4 -O encrypt "fbe-$fs.img"
    else
      mkfs.f2fs -q -f -O encrypt,extra_attr,inode_checksum "fbe-$fs.img"
    fi
    sudo bash -c "mount -o loop fbe-$fs.img mnt && mkdir mnt/plain mnt/enc && echo readable >mnt/plain/a.txt \
      && python3 $key_py mnt/enc && head -c 50000 /dev/urandom >mnt/enc/secret.bin && mkdir mnt/enc/sub \
      && echo hi >mnt/enc/sub/x.txt && echo inline >mnt/enc/small; umount mnt"
    "$bin" android info "fbe-$fs.img" --json >"fbe-$fs.json"
    sch=$(jq_ "fbe-$fs.json" 'd["encryption"]["scheme"]')
    n=$(jq_ "fbe-$fs.json" 'd["encryption"].get("encrypted_entries")')
    [[ $sch == fbe && $n == 5 ]] && ok "FBE $fs: detected, 5 encrypted entries" || bad "FBE $fs: scheme $sch, $n entries"
    rm -rf "xf-$fs"
    "$bin" android extract "fbe-$fs.img" -o "xf-$fs" --progress none >/dev/null || true
    got=$(cd "xf-$fs" && find . -type f | sort | tr '\n' ' ')
    [[ $got == "./plain/a.txt " ]] && ok "FBE $fs: only the plain file extracted" || bad "FBE $fs extract: $got"
  done
fi

if [[ $fail == 0 ]]; then echo "android oracle: all passed"; else echo "android oracle: FAILURES"; fi
exit "$fail"
