#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# End-to-end self test of the virtual drives on a machine with vhba: the disc
# must look real to the kernel and to third-party tools, replayed damage must
# reach them as real read errors, and data views must mount.
#
#   DRIVESALVAGE=path/to/drivesalvage scripts/vtest/selftest.sh [WORKDIR]
#
# Uses only DSTEST devices it creates. `sudo` (non-interactive) is used for
# mount/losetup; those checks are skipped without it. Needs xorriso, blkid,
# sg3-utils, cdparanoia, ddrescue (each check is skipped if its tool is
# missing). Exit status 0 when every check that ran passed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

work=${1:-$(mktemp -d "${TMPDIR:-/tmp}/vtest-self.XXXXXX")}
mkdir -p "$work"
cd "$work" || exit 1
pass=0 fail=0 skip=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
ko() { echo "FAIL  $*"; fail=$((fail + 1)); }
sk() { echo "SKIP  $*"; skip=$((skip + 1)); }
have() { command -v "$1" >/dev/null 2>&1; }
can_sudo() { sudo -n true 2>/dev/null; }
cleanup() { vtest_stop; vtest_data_stop; if mountpoint -q mnt 2>/dev/null; then sudo -n umount mnt; fi; }
trap cleanup EXIT

# Test data: an ISO 9660 with Joliet/Rock Ridge, the same as BIN/CUE, an audio
# CUE, and a mapfile with sectors 300..302 bad.
mkdir -p tree/sub
for i in $(seq 1 40); do head -c 30000 /dev/urandom >"tree/sub/f$i.bin"; done
echo hello >tree/README.TXT
if ! have xorriso; then echo "xorriso is needed to build the test ISO" >&2; exit 2; fi
xorriso -as mkisofs -quiet -V VTESTVOL -J -R -o test.iso tree 2>/dev/null
"$VTEST_BIN" convert test.iso test.cue --to cue >/dev/null || { echo "convert failed" >&2; exit 2; }
head -c $((2352 * 900)) /dev/urandom >audio.bin
printf 'FILE "audio.bin" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:08:00\n' >audio.cue
printf '# Mapfile\n0x0 +\n0x0 0x%x +\n0x%x 0x%x -\n0x%x 0x%x +\n' \
  $((2352 * 300)) $((2352 * 300)) $((2352 * 3)) $((2352 * 303)) \
  $(( $(stat -c %s test.bin) - 2352 * 303 )) >damage.map

# 1. The ISO as a CD: dd, blkid, sg_inq, xorriso, mount.
if vtest_start test.iso; then
  ok "drive up: $VTEST_SR $VTEST_SG ($VTEST_ADDR)"
  if dd if="$VTEST_SR" bs=2048 status=none | cmp -s - test.iso; then ok "dd reads the image"; else ko "dd"; fi
  if have blkid; then
    blkid "$VTEST_SR" | grep -q 'LABEL="VTESTVOL"' && ok "blkid: iso9660 VTESTVOL" || ko "blkid"
  else sk blkid; fi
  if have sg_inq; then
    sg_inq "$VTEST_SG" | grep -q 'Vendor identification: DSTEST' && ok "sg_inq: DSTEST VIRTUAL OPTICAL" || ko "sg_inq"
  else sk sg_inq; fi
  xorriso -indev "$VTEST_SR" -toc 2>&1 | grep -q 'VTESTVOL' && ok "xorriso -indev -toc" || ko "xorriso"
  "$VTEST_BIN" optical identify "$VTEST_SG" --json | grep -q '"vendor": "DSTEST"' && ok "optical identify" || ko "optical identify"
  if can_sudo; then
    mkdir -p mnt
    if sudo -n mount -o ro "$VTEST_SR" mnt && cmp -s mnt/sub/f7.bin tree/sub/f7.bin; then ok "mount -o ro: files match"; else ko "mount"; fi
    sudo -n umount mnt 2>/dev/null
  else sk "mount (no sudo)"; fi
  vtest_stop
else ko "drive for test.iso"; fi

# 2. The BIN/CUE with replayed damage: read errors through the kernel.
if vtest_start test.cue --replay damage.map; then
  dd if="$VTEST_SR" bs=2048 skip=299 count=1 status=none of=/dev/null && ok "good sector before the damage" || ko "sector 299"
  if dd if="$VTEST_SR" bs=2048 skip=301 count=1 status=none of=/dev/null 2>/dev/null; then ko "damaged sector read"; else ok "damaged sector fails (EIO)"; fi
  if have ddrescue; then
    # Direct I/O: through the page cache the kernel fails whole (large) folios.
    ddrescue -d -q -b 2048 -r1 "$VTEST_SR" rescued.iso rescued.map >/dev/null 2>&1
    bad=$(awk '!/^#/ && NF==3 && $3=="-" {print $1, $2}' rescued.map)
    [[ $bad == "0x00096000 0x00001800" ]] && ok "ddrescue maps exactly LBA 300-302 bad" || ko "ddrescue map: $bad"
  else sk ddrescue; fi
  "$VTEST_BIN" optical read "$VTEST_SG" --project read.dsr --passes 2 --json >read.json 2>/dev/null
  un=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["unrecovered_ranges"])' read.json 2>/dev/null)
  [[ $un == "[[300, 303]]" ]] && ok "optical read --project: unrecovered [300, 303)" || ko "optical read: $un"
  vtest_stop
else ko "drive for test.cue"; fi

# 3. Audio: cdparanoia sees the TOC and rips track 1 bit-exactly.
if have cdparanoia; then
  if vtest_start audio.cue; then
    cdparanoia -Q -d "$VTEST_SR" 2>&1 | grep -q 'TOTAL *900' && ok "cdparanoia -Q: 2 tracks, 900 sectors" || ko "cdparanoia -Q"
    cdparanoia -q -d "$VTEST_SR" 1 t1.wav >/dev/null 2>&1
    if tail -c +45 t1.wav | cmp -s - <(head -c $((2352 * 600)) audio.bin); then ok "cdparanoia rip of track 1 is bit-exact"; else ko "cdparanoia rip"; fi
    vtest_stop
  else ko "drive for audio.cue"; fi
else sk cdparanoia; fi

# 4. Data view (no vhba) of the BIN/CUE: the user data equals the ISO.
if vtest_data_start test.cue; then
  cmp -s "$VTEST_FILE" test.iso && ok "data view equals the ISO" || ko "data view"
  vtest_data_stop
else ko "data view"; fi

echo "vtest selftest: $pass passed, $fail failed, $skip skipped (work dir $work)"
((fail == 0))
