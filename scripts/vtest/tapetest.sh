#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# tapetest: SCSI tape end to end (docs/SCSI.md, "Tapes") on a simulated
# tape only: the kernel's scsi_debug with ptype=1 (a sequential-access
# device the st driver attaches to).
#
# The test writes its own content to that simulated tape with mt and dd
# through st (drivesalvage itself never writes): a GNU tar in 10 KiB blocks,
# a pax archive in 64 KiB blocks, a cpio (newc) in 512-byte blocks and
# random data in 32 KiB blocks with a short last block, each followed by a
# filemark. Then it checks:
#
#   tape identify        vendor/product (sg_inq), block limits, variable
#                        block mode, position 0 after a rewind
#   tape read /dev/nstN  four images, byte-identical to dd reading the
#                        same tape through st, with the lengths and block
#                        sizes written; the map and report. (scsi_debug
#                        keeps only the first 4 bytes of a tape block, so
#                        contents and format detection are covered by the
#                        unit tests on a simulated drive instead.)
#   tape read /dev/sgN   the same through the SCSI generic node
#   refusals             --rewind without --allow-tape-motion; the
#                        rewinding /dev/stN; a non-empty OUTDIR
#
#   DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/tapetest.sh [WORKDIR]
#
# Needs root (or passwordless sudo), mt (mt-st), sg3_utils, GNU tar, cpio
# and python3. Refuses to run when scsi_debug is already loaded. Holds
# /tmp/ds-scsi_debug.lock while the module is loaded and unloads it on exit.
# The tape is found by its sysfs vendor/model ("Linux"/"scsi_debug") and
# type 1 under a scsi_debug host, never by node name. PASS/FAIL lines; exit
# status 0 when all passed.
set -uo pipefail
DS=${DRIVESALVAGE:-drivesalvage}
W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/tapetest.XXXXXX")}
mkdir -p "$W"
W=$(cd "$W" && pwd)
pass=0 fail=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
ko() { echo "FAIL  $*"; fail=$((fail + 1)); }
check() { # NAME COMMAND...
  local n=$1; shift
  if "$@" >"$W/check-$n.log" 2>&1; then ok "$n"; else ko "$n (see $W/check-$n.log)"; tail -5 "$W/check-$n.log"; fi
}
SUDO=
[[ $(id -u) -eq 0 ]] || SUDO="sudo -n"
for t in python3 mt sg_inq tar cpio flock; do
  command -v "$t" >/dev/null || { echo "tapetest: $t is needed" >&2; exit 2; }
done
if [[ $DS == */* ]]; then DS=$(cd "$(dirname "$DS")" && pwd)/$(basename "$DS"); fi

exec 9>/tmp/ds-scsi_debug.lock
flock -w 600 9 || { echo "tapetest: another test holds the scsi_debug lock" >&2; exit 2; }
if [[ -d /sys/module/scsi_debug ]]; then
  echo "tapetest: scsi_debug is already loaded (not ours); not touching it" >&2
  exit 2
fi
cleanup() {
  local i
  for ((i = 0; i < 20; i++)); do
    [[ -d /sys/module/scsi_debug ]] || break
    $SUDO rmmod scsi_debug 2>/dev/null || sleep 1
  done
  [[ -d /sys/module/scsi_debug ]] && echo "tapetest: could not unload scsi_debug" >&2
}
trap cleanup EXIT
$SUDO modprobe scsi_debug ptype=1 num_tgts=1 dev_size_mb=16 ||
  { echo "tapetest: modprobe scsi_debug failed" >&2; exit 2; }
udevadm settle 2>/dev/null || sleep 3

NST= ST= SG=
for i in {1..30}; do
  for d in /sys/bus/scsi/devices/*:*:*:*; do
    [[ -f $d/vendor && -f $d/model && -f $d/type ]] || continue
    [[ $(tr -d ' ' <"$d/vendor") == Linux && $(tr -d ' ' <"$d/model") == scsi_debug && $(cat "$d/type") == 1 ]] || continue
    host=${d##*/}; host=host${host%%:*}
    [[ $(cat "/sys/class/scsi_host/$host/proc_name" 2>/dev/null) == scsi_debug ]] || continue
    NST=$(ls "$d/scsi_tape" 2>/dev/null | grep -E '^nst[0-9]+$' | head -1)
    ST=${NST#n}
    SG=$(ls "$d/scsi_generic" 2>/dev/null | head -1)
  done
  [[ -n $NST && -n $SG ]] && break
  sleep 1
done
[[ -n $NST && -n $SG ]] || { echo "tapetest: the simulated tape did not appear (st loaded?)" >&2; exit 2; }
NST=/dev/$NST ST=/dev/$ST SG=/dev/$SG
echo "tapetest: tape $NST ($SG) in $W"

# ---- content, written by the test through st ---------------------------------
C=$W/content
mkdir -p "$C/tree/sub"
seq 1 30000 >"$C/tree/numbers.txt"
head -c 200000 /dev/urandom >"$C/tree/sub/random.bin"
(cd "$C" && tar --format=gnu -cf a.tar tree && tar --format=pax -cf b.tar tree &&
  (cd tree && find . | cpio -o -H newc >../c.cpio 2>/dev/null))
head -c 300000 /dev/urandom >"$C/d.bin"
$SUDO mt -f "$NST" rewind
$SUDO mt -f "$NST" setblk 0
write_file() { # FILE BS (st writes the filemark when dd closes the node)
  $SUDO dd if="$1" of="$NST" bs="$2" status=none
}
write_file "$C/a.tar" 10240
write_file "$C/b.tar" 65536
write_file "$C/c.cpio" 512
write_file "$C/d.bin" 32768
$SUDO mt -f "$NST" rewind

# The oracle: st reading the tape back, file by file.
mkdir -p "$W/dd"
for i in 0 1 2 3; do $SUDO dd if="$NST" of="$W/dd/$i" bs=1M status=none; done
$SUDO mt -f "$NST" rewind

# ---- identify -----------------------------------------------------------------
$SUDO "$DS" tape identify "$NST" --json >"$W/identify.json" 2>"$W/identify.err"
$SUDO sg_inq "$SG" >"$W/sg_inq.txt" 2>&1
check identify python3 -s - "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
r = json.load(open(f"{w}/identify.json"))["result"]
t = open(f"{w}/sg_inq.txt").read()
for k, lab in (("vendor", "Vendor identification"), ("product", "Product identification")):
    assert re.search(lab + r":\s*(.*)", t).group(1).strip() == r["inquiry"][k].strip(), k
assert r["inquiry"]["peripheral_type"] == 1
assert r["ready"] == "ready", r["ready"]
assert r["block_limits"]["max_block_len"] > 0, r["block_limits"]
assert r["mode"]["block_len"] == 0, r["mode"]
assert r["position"]["block"] == 0, r["position"]
print("ok", r["inquiry"]["vendor"], r["block_limits"], r["log_pages"], r["notes"], r["errors"])
EOF
check identify-text bash -c "$SUDO '$DS' tape identify '$NST' | grep -q 'Block size: *variable'"

# ---- read -------------------------------------------------------------------
compare() { # OUTDIR
  python3 -s - "$1" "$C" "$W/dd" <<'EOF'
import hashlib, json, sys
out, c, dd = sys.argv[1:4]
r = json.load(open(f"{out}/report.json"))
h = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
src = [("a.tar", 10240), ("b.tar", 65536), ("c.cpio", 512), ("d.bin", 32768)]
assert len(r["files"]) == 4, [f["image"] for f in r["files"]]
for i, (s, bs) in enumerate(src):
    img = f"{out}/file-{i:04}.bin"
    # Byte-identical to st reading the same tape.
    assert h(img) == h(f"{dd}/{i}"), (img, "dd")
    data, orig = open(img, "rb").read(), open(f"{c}/{s}", "rb").read()
    # The blocks as written. scsi_debug keeps only the first 4 bytes of a
    # tape block (the rest reads as zeros), so those are compared.
    assert len(data) == len(orig), (s, len(data), len(orig))
    for o in range(0, len(orig), bs):
        assert data[o:o + 4] == orig[o:o + 4], (s, o)
    f = r["files"][i]
    want = {bs: len(orig) // bs}
    if len(orig) % bs:
        want[len(orig) % bs] = 1
    got = {int(k): v for k, v in f["block_sizes"].items()}
    assert got == want, (s, got, want)
    assert f["ended_by"] == "filemark", f
assert r["bad_blocks"] == 0 and not r["stopped_on_error"], r
assert r["end"].startswith("end of the recorded data"), r["end"]
assert r["map"] == "tape.map"
print("ok", r["end"], [f["block_sizes"] for f in r["files"]])
EOF
}
$SUDO "$DS" tape read "$NST" "$W/read-nst" --json >"$W/read-nst.json" 2>"$W/read-nst.err"
echo "rc=$?" >>"$W/read-nst.err"
check read-nst compare "$W/read-nst"
check read-nst-map grep -qP "^0\t0\t37\t378880\t10240x37\t0\t" "$W/read-nst/tape.map"
$SUDO mt -f "$NST" rewind
$SUDO "$DS" tape read "$SG" "$W/read-sg" >"$W/read-sg.txt" 2>"$W/read-sg.err"
echo "rc=$?" >>"$W/read-sg.err"
check read-sg compare "$W/read-sg"

# ---- refusals and opt-in motion -------------------------------------------------
check refuse-rewind bash -c "$SUDO '$DS' tape read '$NST' '$W/r1' --rewind 2>&1 | grep -q 'allow-tape-motion'"
check refuse-st bash -c "$SUDO '$DS' tape identify '$ST' 2>&1 | grep -q 'rewinding tape node'"
check refuse-nonempty bash -c "$SUDO '$DS' tape read '$NST' '$W/read-nst' 2>&1 | grep -q 'not empty'"
$SUDO "$DS" tape read "$NST" "$W/read-rw" --rewind --allow-tape-motion --json >"$W/read-rw.json" 2>"$W/read-rw.err"
check read-rewind compare "$W/read-rw"
check unload-refused bash -c "$SUDO '$DS' tape unload '$NST' 2>&1 | grep -q 'allow-tape-motion'"
$SUDO chown -R "$(id -u):$(id -g)" "$W" 2>/dev/null

echo "tapetest: $pass passed, $fail failed (work dir $W)"
[[ $fail -eq 0 ]]
