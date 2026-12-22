#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# formats-a-oracle.sh - cross-check CHD, MDS, NRG and CDI support against
# black-box tools: chdman (MAME) in both directions, and CDEmu (via
# cdemu-dump.sh) for the formats it reads. Generated data only.
#
# Usage: formats-a-oracle.sh DRIVESALVAGE_BINARY WORKDIR [CDI_FIXTURE_CMD]
#   CDI_FIXTURE_CMD: a command run with DS_CDI_ORACLE=WORKDIR that writes
#   WORKDIR/x.cdi from WORKDIR/data.bin (e.g. the ignored
#   cdi::tests::write_cdi_for_oracle test). Without it the CDI check is skipped.
#
# Prints PASS/FAIL lines and exits 1 if any check failed.
set -uo pipefail
DS=$(realpath "$1")
W=$2
CDI_CMD=${3:-}
HERE=$(dirname "$(realpath "$0")")
rm -rf "$W"
mkdir -p "$W"
W=$(realpath "$W")
cd "$W" || exit 1
pass=0 fail=0
ok() { echo "PASS $*"; pass=$((pass + 1)); }
bad() { echo "FAIL $*"; fail=$((fail + 1)); }
check() {
  local what=$1
  shift
  if "$@" >"$W/last.log" 2>&1; then ok "$what"; else bad "$what"; sed 's/^/    /' "$W/last.log" | tail -8; fi
}
py() { python3 -I "$@"; }

# Compare helper: equal files, or equal TOC (READ TOC format 0) with our layout.
cat >"$W/cmp.py" <<'PY'
import json, sys
def toc(path):
    b = open(path, 'rb').read()
    out = []
    for i in range(4, len(b) - 7, 8):
        ctl, tno = b[i + 1] & 0x0F, b[i + 2]
        lba = int.from_bytes(b[i + 4:i + 8], 'big', signed=True)
        out.append((tno, lba, ctl & 4))
    return out
def ours(path):
    r = json.load(open(path))['result']
    t = [(x['number'], x['start'], 4 if x['mode'] != 'audio' else 0) for x in r['tracks']]
    return t + [(0xAA, r['leadout'], t[-1][2])]
def interleave(sub):
    # CloneCD SUB (P..W, 12 bytes each) -> raw interleaved P-W (one bit per channel).
    out = bytearray(len(sub))
    for s in range(0, len(sub) - 95, 96):
        for i in range(96):
            v = 0
            for c in range(8):
                v |= ((sub[s + c * 12 + i // 8] >> (7 - i % 8)) & 1) << (7 - c)
            out[s + i] = v
    return bytes(out)
cmd = sys.argv[1]
if cmd == 'sub':
    # Pregaps of tracks after the first are skipped: CDEmu synthesizes their Q.
    a, b = bytearray(open(sys.argv[2], 'rb').read()), bytearray(interleave(open(sys.argv[3], 'rb').read()))
    for t in json.load(open(sys.argv[4]))['result']['tracks'][1:]:
        for x in (a, b):
            x[t['first'] * 96:t['start'] * 96] = bytes((t['start'] - t['first']) * 96)
    sys.exit(0 if a == b else 1)
if cmd == 'same-but-pregaps':
    # B's pregaps of tracks after the first: CDEmu presents them as zeros.
    S = 2352
    a, b = open(sys.argv[2], 'rb').read(), bytearray(open(sys.argv[3], 'rb').read())
    r = json.load(open(sys.argv[4]))['result']
    for t in r['tracks'][1:]:
        b[t['first'] * S:t['start'] * S] = bytes((t['start'] - t['first']) * S)
    sys.exit(0 if a == bytes(b) else 1)
if cmd == 'toc':
    a, b = toc(sys.argv[2]), ours(sys.argv[3])
    print('cdemu', a); print('ours ', b)
    sys.exit(0 if a == b else 1)
if cmd == 'same':
    a, b = open(sys.argv[2], 'rb').read(), open(sys.argv[3], 'rb').read()
    n = min(len(a), len(b))
    if a == b:
        sys.exit(0)
    first = next((i for i in range(n) if a[i] != b[i]), n)
    print(f'differ: sizes {len(a)} {len(b)}, first difference at byte {first} (sector {first // 2352})')
    sys.exit(1)
if cmd == 'chdraw':
    # chdman extractraw output (2448-byte frames, audio big-endian, tracks
    # padded to 4 frames) against a CloneCD IMG/SUB pair and our layout.
    raw, img, sub, lay = sys.argv[2:6]
    raw, img, sub = open(raw, 'rb').read(), open(img, 'rb').read(), interleave(open(sub, 'rb').read())
    r = json.load(open(lay))['result']
    exp = bytearray()
    for t in r['tracks']:
        first, end = t['first'], t['end']
        for lba in range(first, end):
            m = bytearray(img[lba * 2352:(lba + 1) * 2352])
            if t['mode'] == 'audio':
                m[0::2], m[1::2] = m[1::2], m[0::2]
            exp += m + sub[lba * 96:(lba + 1) * 96]
        exp += bytes(2448 * ((-(end - first)) % 4))
    print(f'expected {len(exp)} bytes, chdman gave {len(raw)}')
    sys.exit(0 if raw[:len(exp)] == bytes(exp) and not any(raw[len(exp):]) else 1)
PY

# 1. Source disc: an ISO 9660 Mode 1 track (our master) and two audio tracks,
#    the first with a stored 2-second pregap.
mkdir tree
py -c "import random,sys; r=random.Random(5); open('tree/a.dat','wb').write(bytes(r.randrange(256) for _ in range(700000)))"
echo "oracle" >tree/readme.txt
"$DS" master tree -o data.cue --volid ORACLE --date 2026-01-01T00:00:00Z >/dev/null || { echo "master failed"; exit 1; }
py -c "
import random; r=random.Random(9)
open('a2.bin','wb').write(bytes(r.randrange(256) for _ in range(650*2352)))
open('a3.bin','wb').write(bytes(r.randrange(256) for _ in range(301*2352)))"
cat >src.cue <<'CUE'
FILE "data.bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE "a2.bin" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
FILE "a3.bin" BINARY
  TRACK 03 AUDIO
    INDEX 01 00:00:00
CUE
"$DS" inspect src.cue --json >src.json
"$DS" convert src.cue s.ccd >/dev/null # reference IMG (+ generated SUB)

# 2. CHD, chdman -> us.
chdman createcd -f -i src.cue -o theirs.chd >/dev/null 2>&1
check "chd: ours reads chdman's CD CHD and verifies its SHA-1s" "$DS" inspect theirs.chd --verify
"$DS" convert theirs.chd t.ccd >/dev/null
check "chd: chdman's CD CHD reads back bit-exact (main channel)" py cmp.py same t.img s.img
"$DS" inspect theirs.chd --json >theirs.json
check "chd: chdman's CD CHD has the source's track layout" \
  py -c "import json;a,b=(json.load(open(f))['result']['tracks'] for f in ('theirs.json','src.json'));\
k=lambda t:[(x['number'],x['start'],x['length'],x['pregap'],x['mode']) for x in t];print(k(a));print(k(b));exit(k(a)!=k(b))"

# 3. CHD, us -> chdman.
"$DS" convert src.cue ours.chd >/dev/null
check "chd: chdman verify accepts our CD CHD" chdman verify -i ours.chd
chdman extractcd -f -i ours.chd -o x.cue -ob x.bin >/dev/null 2>&1
"$DS" convert x.cue x.ccd >/dev/null
check "chd: chdman extractcd of our CHD is bit-exact (main channel)" py cmp.py same x.img s.img
sha() { chdman info -i "$1" | awk '/^SHA1:/{print $2}'; }
dsha() { chdman info -i "$1" | awk '/^Data SHA1:/{print $3}'; }
check "chd: our CD CHD has chdman's data SHA-1 for the same disc" test "$(dsha ours.chd)" = "$(dsha theirs.chd)"
check "chd: our CD CHD has chdman's overall SHA-1 (data + metadata)" test "$(sha ours.chd)" = "$(sha theirs.chd)"
chdman info -i ours.chd | grep -E 'Metadata|TRACK' >ours.meta
chdman info -i theirs.chd | grep -E 'Metadata|TRACK' >theirs.meta
check "chd: our CHT2 track metadata equals chdman's" cmp ours.meta theirs.meta

# 4. CHD with subchannel (RW_RAW) from a CloneCD image.
"$DS" convert s.ccd sub.chd >/dev/null
check "chd: chdman verify accepts our CD CHD with subchannel" chdman verify -i sub.chd
chdman extractraw -f -i sub.chd -o sub.raw >/dev/null 2>&1
check "chd: chdman's raw hunk data equals main + subchannel frames" py cmp.py chdraw sub.raw s.img s.sub src.json
"$DS" convert sub.chd u.ccd >/dev/null
check "chd: subchannel CHD reads back bit-exact (main)" py cmp.py same u.img s.img
check "chd: subchannel CHD reads back bit-exact (subchannel)" py cmp.py same u.sub s.sub

# 5. DVD CHD both ways.
"$DS" master tree -o d.iso --volid ORACLEDVD --date 2026-01-01T00:00:00Z >/dev/null
chdman createdvd -f -i d.iso -o theirs-dvd.chd >/dev/null 2>&1
check "chd: ours reads chdman's DVD CHD and verifies it" "$DS" inspect theirs-dvd.chd --verify
"$DS" convert theirs-dvd.chd td.iso >/dev/null
check "chd: chdman's DVD CHD reads back bit-exact" cmp td.iso d.iso
"$DS" convert d.iso ours-dvd.chd >/dev/null
check "chd: chdman verify accepts our DVD CHD" chdman verify -i ours-dvd.chd
chdman extractdvd -f -i ours-dvd.chd -o xd.iso >/dev/null 2>&1
check "chd: chdman extractdvd of our DVD CHD is bit-exact" cmp xd.iso d.iso
check "chd: our DVD CHD has chdman's overall SHA-1" test "$(sha ours-dvd.chd)" = "$(sha theirs-dvd.chd)"

# 6. CDEmu reads our MDS, NRG and (fixture) CDI; compare TOC and sectors.
"$DS" convert src.cue ours.mds >/dev/null
"$DS" convert src.cue ours.nrg >/dev/null
"$DS" convert s.ccd sub.mds >/dev/null
if [[ -n $CDI_CMD ]]; then DS_CDI_ORACLE=$W bash -c "$CDI_CMD" >/dev/null 2>&1; fi
dump() { bash "$HERE/cdemu-dump.sh" "$@" >>"$W/cdemu.log" 2>&1; }
# CDEmu presents the pregap of MDS tracks after the first as zeros although
# the MDF holds it (we read the stored bytes); those ranges are compared as zero.
for f in ours.mds ours.nrg; do
  dump --first-lba 0 "$f" "cd-$f"
  "$DS" inspect "$f" --json >"$f.json"
  check "cdemu: $f TOC matches ours" py cmp.py toc "cd-$f/toc-fmt0.bin" "$f.json"
done
check "cdemu: ours.mds sectors match the source (pregaps: zeros)" \
  py cmp.py same-but-pregaps cd-ours.mds/main.bin s.img src.json
check "cdemu: ours.nrg sectors match the source" py cmp.py same cd-ours.nrg/main.bin s.img
dump --sub --first-lba 0 sub.mds cd-sub.mds
"$DS" inspect sub.mds --json >sub.mds.json
check "cdemu: sub.mds TOC matches ours" py cmp.py toc cd-sub.mds/toc-fmt0.bin sub.mds.json
check "cdemu: sub.mds sectors match (pregaps: zeros)" \
  py cmp.py same-but-pregaps cd-sub.mds/main.bin s.img src.json
check "cdemu: sub.mds subchannel matches the stored one (pregaps skipped)" \
  py cmp.py sub cd-sub.mds/sub.bin s.sub src.json
if [[ -f x.cdi ]]; then
  dump --first-lba 0 x.cdi cd-x.cdi
  "$DS" inspect x.cdi --json >x.cdi.json
  "$DS" convert x.cdi xc.ccd >/dev/null
  check "cdemu: x.cdi TOC matches ours" py cmp.py toc cd-x.cdi/toc-fmt0.bin x.cdi.json
  check "cdemu: x.cdi sectors match ours" py cmp.py same cd-x.cdi/main.bin xc.img
else
  echo "SKIP cdi (no fixture command)"
fi

echo "formats-a oracle: $pass passed, $fail failed"
((fail == 0))
