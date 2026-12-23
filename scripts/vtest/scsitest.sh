#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# scsitest: SCSI disks end to end (docs/SCSI.md) on simulated disks only.
#
# Loads the kernel's scsi_debug module (a RAM-backed SCSI disk) with two
# targets of two logical units each (an "enclosure" of four disks), 4 KiB
# physical blocks and four injected MEDIUM ERROR sectors (LBA 1000-1003),
# then checks, against sg3_utils and smartctl as black-box oracles:
#
#   identify --type scsi --json   vendor/product/revision (sg_inq), VPD page
#                                 list, serial and LU name (sg_vpd), capacity
#                                 and block sizes (sg_readcap -l), the sysfs
#                                 transport path (host driver scsi_debug)
#   identify (no --type)          auto-detection says SCSI and why
#   logs --type scsi --json       supported log pages (sg_logs), temperature
#                                 (sg_logs -p 0xd), a health verdict
#   four logical units            four distinct LU names
#   image (read(2) path)          one bad area holding the four sectors, no
#                                 larger than a page-cache folio (64 KiB)
#   image --idirect               exactly the four bad sectors (O_DIRECT)
#   image --command-timeout       the same through SG_IO READ (16), with the
#                                 sense explained ("medium error at LBA 1000")
#
#   DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/scsitest.sh [WORKDIR]
#
# Needs root (or passwordless sudo) for modprobe/rmmod, sg3_utils, smartctl
# and python3. Refuses to run when scsi_debug is already loaded (someone
# else's). Holds /tmp/ds-scsi_debug.lock while the module is loaded and
# unloads it on exit. Disks are found by their sysfs vendor/model
# ("Linux"/"scsi_debug") under a host whose driver is scsi_debug, never by
# node name; nothing else is opened. Prints PASS/FAIL lines; exit status 0
# when all passed.
set -uo pipefail
DS=${DRIVESALVAGE:-drivesalvage}
W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/scsitest.XXXXXX")}
mkdir -p "$W"
W=$(cd "$W" && pwd)
pass=0 fail=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
ko() { echo "FAIL  $*"; fail=$((fail + 1)); }
SUDO=
[[ $(id -u) -eq 0 ]] || SUDO="sudo -n"
for t in python3 sg_inq sg_vpd sg_logs sg_readcap smartctl flock; do
  command -v "$t" >/dev/null || { echo "scsitest: $t is needed" >&2; exit 2; }
done
if [[ $DS == */* ]]; then DS=$(cd "$(dirname "$DS")" && pwd)/$(basename "$DS"); fi

exec 9>/tmp/ds-scsi_debug.lock
flock -w 600 9 || { echo "scsitest: another test holds the scsi_debug lock" >&2; exit 2; }
if [[ -d /sys/module/scsi_debug ]]; then
  echo "scsitest: scsi_debug is already loaded (not ours); not touching it" >&2
  exit 2
fi
cleanup() {
  local i
  for ((i = 0; i < 20; i++)); do
    [[ -d /sys/module/scsi_debug ]] || break
    $SUDO rmmod scsi_debug 2>/dev/null || sleep 1
  done
  [[ -d /sys/module/scsi_debug ]] && echo "scsitest: could not unload scsi_debug" >&2
}
trap cleanup EXIT
$SUDO modprobe scsi_debug dev_size_mb=32 num_tgts=2 max_luns=2 sector_size=512 \
  physblk_exp=3 opts=2 medium_error_start=1000 medium_error_count=4 ||
  { echo "scsitest: modprobe scsi_debug failed" >&2; exit 2; }
udevadm settle 2>/dev/null || sleep 3

# Our disks: vendor/model in sysfs, under a scsi_debug host.
disks=()
for i in {1..30}; do
  disks=()
  for d in /sys/bus/scsi/devices/*:*:*:*; do
    [[ -f $d/vendor && -f $d/model ]] || continue
    [[ $(tr -d ' ' <"$d/vendor") == Linux && $(tr -d ' ' <"$d/model") == scsi_debug ]] || continue
    host=${d##*/}; host=host${host%%:*}
    [[ $(cat "/sys/class/scsi_host/$host/proc_name" 2>/dev/null) == scsi_debug ]] || continue
    for b in "$d"/block/*; do [[ -e $b ]] && disks+=("/dev/${b##*/}"); done
  done
  [[ ${#disks[@]} -ge 4 ]] && break
  sleep 1
done
if [[ ${#disks[@]} -lt 4 ]]; then
  echo "scsitest: expected 4 scsi_debug disks, found ${#disks[@]}" >&2
  exit 2
fi
for d in "${disks[@]}"; do $SUDO chmod a+r "$d"; done
echo "scsitest: disks ${disks[*]} in $W"
D=${disks[0]}

py() { python3 -s - "$@"; }
check() { # NAME COMMAND...
  local n=$1; shift
  if "$@" >"$W/check-$n.log" 2>&1; then ok "$n"; else ko "$n (see $W/check-$n.log)"; tail -5 "$W/check-$n.log"; fi
}

# ---- identify ---------------------------------------------------------------
$SUDO "$DS" identify "$D" --type scsi --json >"$W/identify.json" 2>"$W/identify.err"
echo "identify rc=$?" >>"$W/identify.err"
$SUDO sg_inq "$D" >"$W/sg_inq.txt" 2>&1
$SUDO sg_vpd -p sv -r "$D" >"$W/sg_vpd_sv.bin" 2>/dev/null
$SUDO sg_vpd -p sn "$D" >"$W/sg_vpd_sn.txt" 2>&1
$SUDO sg_vpd -p di "$D" >"$W/sg_vpd_di.txt" 2>&1
$SUDO sg_readcap -l "$D" >"$W/sg_readcap.txt" 2>&1
check identify-inquiry py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
j = json.load(open(f"{w}/identify.json"))["result"]
q = j["inquiry"]
t = open(f"{w}/sg_inq.txt").read()
for k, lab in (("vendor", "Vendor identification"), ("product", "Product identification"), ("revision", "Product revision level")):
    m = re.search(lab + r":\s*(.*)", t)
    assert m and m.group(1).strip() == q[k].strip(), (k, q[k], m and m.group(1))
assert q["peripheral_type"] == 0, q
assert j["identity_path"], j
print("ok", q["vendor"], q["product"], q["revision"], j["identity_path"])
EOF
check identify-vpd py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
j = json.load(open(f"{w}/identify.json"))["result"]
sv = open(f"{w}/sg_vpd_sv.bin", "rb").read()
want = sorted(f"{p:02x}" for p in sv[4:4 + int.from_bytes(sv[2:4], "big")])
got = sorted(p.rstrip("h").lower() for p in j["vpd_pages"])
assert want and got == want, (got, want)
sn = re.search(r"serial number:\s*(\S+)", open(f"{w}/sg_vpd_sn.txt").read()).group(1)
assert j["serial"].strip() == sn, (j["serial"], sn)
di = open(f"{w}/sg_vpd_di.txt").read()
naa = re.search(r"0x([0-9a-f]{16,32})", di).group(1)
assert naa in (j["wwn"] or "").lower().replace("naa.", ""), (j["wwn"], naa)
print("ok pages", got, "serial", sn, "naa", naa)
EOF
check identify-capacity py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
c = json.load(open(f"{w}/identify.json"))["result"]["capacity"]
t = open(f"{w}/sg_readcap.txt").read()
blocks = int(re.search(r"Last LBA=(\d+)", t).group(1)) + 1
blen = int(re.search(r"Logical block length=(\d+)", t).group(1))
exp = int(re.search(r"Logical blocks per physical block exponent=(\d+)", t).group(1))
assert (c["blocks"], c["block_len"]) == (blocks, blen), (c, blocks, blen)
assert c["bytes"] == 32 * 1024 * 1024, c
assert c["logical_per_physical"] == 1 << exp and c["physical_block_len"] == 4096, c
print("ok", blocks, blen, exp)
EOF
check identify-transport py "$W" <<'EOF'
import json, sys
t = json.load(open(sys.argv[1] + "/identify.json"))["result"]["transport"]
assert t and t["host_driver"] == "scsi_debug" and t["usb"] is None, t
print("ok", t["hctl"], t["bus"])
EOF
$SUDO "$DS" identify "$D" --json >"$W/identify-auto.json" 2>"$W/identify-auto.err"
check identify-auto py "$W" <<'EOF'
import json, sys
j = json.load(open(sys.argv[1] + "/identify-auto.json"))["result"]
assert "inquiry" in j and j["ata_identify"] is None, list(j)
assert "ATA" in j["identity_reason"] or "SCSI" in j["identity_reason"], j["identity_reason"]
print("ok", j["identity_path"], "-", j["identity_reason"])
EOF
check identify-text bash -c "$SUDO '$DS' identify '$D' --type scsi | tee /dev/stderr | grep -q 'scsi_debug'"

# ---- logs -------------------------------------------------------------------
$SUDO "$DS" logs "$D" --type scsi --json >"$W/logs.json" 2>"$W/logs.err"
$SUDO sg_logs "$D" >"$W/sg_logs.txt" 2>&1
$SUDO sg_logs -p 0xd "$D" >"$W/sg_logs_d.txt" 2>&1
$SUDO smartctl -x "$D" >"$W/smartctl.txt" 2>&1
check logs-pages py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
j = json.load(open(f"{w}/logs.json"))["result"]
want = sorted(set(m.lower() for m in re.findall(r"^\s+0x([0-9a-fA-F]{2})\s", open(f"{w}/sg_logs.txt").read(), re.M)))
got = sorted(p.rstrip("h").lower() for p in j["supported_pages"])
assert want and got == want, (got, want)
print("ok", got)
EOF
check logs-temperature py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
j = json.load(open(f"{w}/logs.json"))["result"]
m = re.search(r"Current temperature\s*=\s*(\d+)", open(f"{w}/sg_logs_d.txt").read())
assert m and j["temperature"]["current_c"] == int(m.group(1)), (j["temperature"], m and m.group(1))
print("ok", m.group(1))
EOF
check smartctl-compare py "$W" <<'EOF'
import json, re, sys
w = sys.argv[1]
i = json.load(open(f"{w}/identify.json"))["result"]
t = open(f"{w}/smartctl.txt").read()
cap = int(re.search(r"User Capacity:\s*([\d,]+) bytes", t).group(1).replace(",", ""))
sn = re.search(r"Serial number:\s*(\S+)", t).group(1)
assert cap == i["capacity"]["bytes"] and sn == i["serial"].strip(), (cap, sn)
lu = re.search(r"Logical Unit id:\s*0x([0-9a-f]+)", t)
assert not lu or lu.group(1) in i["wwn"].lower(), (lu.group(1), i["wwn"])
print("ok", cap, sn, lu and lu.group(1))
EOF
check logs-health py "$W" <<'EOF'
import json, sys
h = json.load(open(sys.argv[1] + "/logs.json"))["result"]["health"]
assert h["verdict"] in ("good", "watch", "failing", "unknown"), h
print("ok", h)
EOF
check logs-text bash -c "$SUDO '$DS' logs '$D' --type scsi | grep -qi 'health'"

# ---- four logical units -----------------------------------------------------
for d in "${disks[@]}"; do $SUDO "$DS" identify "$d" --type scsi --json; echo; done >"$W/all.jsonl" 2>/dev/null
check four-units py "$W" <<'EOF'
import json, sys
dec = json.JSONDecoder(); s = open(sys.argv[1] + "/all.jsonl").read(); i = 0; ids = []
while True:
    s2 = s[i:].lstrip()
    if not s2: break
    v, n = dec.raw_decode(s2); v = v["result"]; i = len(s) - len(s2) + n; ids.append((v["wwn"], v["transport"]["hctl"]))
assert len(ids) == 4 and len({w for w, _ in ids}) == 4, ids
print("ok", ids)
EOF

# ---- imaging with injected medium errors ------------------------------------
img_check() { # DIR exact|near
  py "$W/$1" "$2" <<'EOF'
import sys
d, mode = sys.argv[1], sys.argv[2]
bad = []
for line in open(d + "/map"):
    f = line.split()
    if line.startswith("#") or len(f) != 3 or not f[1].startswith("0x"): continue
    pos, size, st = int(f[0], 16), int(f[1], 16), f[2]
    if st != "+": bad.append((pos, size, st))
want = (1000 * 512, 4 * 512, "-")
if mode == "exact":
    assert bad == [want], bad
else:
    # Through the page cache the kernel fails a whole folio (up to 64 KiB
    # here) around a bad sector: the four are bad, and every bad area lies
    # inside the 64 KiB folio that holds them.
    lo = want[0] // 65536 * 65536
    assert bad and all(st == "-" and lo <= p and p + n <= lo + 65536 for p, n, st in bad), bad
    assert any(p <= want[0] and p + n >= want[0] + want[1] for p, n, _ in bad), bad
img = open(d + "/img", "rb").read()
assert len(img) == 32 << 20, len(img)
print("ok bad", bad)
EOF
}
image() { # DIR OPTIONS...
  local d=$W/$1; shift
  mkdir -p "$d"
  $SUDO "$DS" image "$D" "$d/img" "$d/map" --allow-device-source --allow-unverified-placement \
    --progress none "$@" >"$d/out.txt" 2>&1
  echo "rc=$?" >>"$d/out.txt"
}
image img-read
check image-read img_check img-read near
image img-direct --idirect
check image-direct img_check img-direct exact
image img-sg --command-timeout 5000
check image-sg img_check img-sg exact
check image-sg-sense grep -q "last sense: medium error" "$W/img-sg/out.txt"

# ---- the disk goes away mid-run and comes back under a new node -------------
# Slow every command down (20 ms), start an SG_IO image with --wait-reconnect,
# delete the disk from the SCSI midlayer, then rescan its host: the disk comes
# back (as another sdX while the old one is still held open) and is found again
# by its VPD 80h/83h identity; the three other units of the same size are not.
reconnect_run() { # MODE(sg|read)
  local d=$W/img-rc-$1 name=${D#/dev/} hctl host pid extra=()
  [[ $1 == sg ]] && extra=(--command-timeout 5000)
  hctl=$(basename "$(readlink -f "/sys/block/$name/device")")
  host=host${hctl%%:*}
  mkdir -p "$d"
  echo 20000000 | $SUDO tee /sys/bus/pseudo/drivers/scsi_debug/ndelay >/dev/null
  $SUDO "$DS" image "$D" "$d/img" "$d/map" --allow-device-source --allow-unverified-placement \
    --progress none --wait-reconnect=60 "${extra[@]}" >"$d/out.txt" 2>&1 &
  pid=$!
  sleep 3
  echo 1 | $SUDO tee "/sys/block/$name/device/delete" >/dev/null
  sleep 2
  IFS=: read -r _ c t l <<<"$hctl"
  echo "$c $t $l" | $SUDO tee "/sys/class/scsi_host/$host/scan" >/dev/null
  wait "$pid"
  echo "rc=$?" >>"$d/out.txt"
  echo 0 | $SUDO tee /sys/bus/pseudo/drivers/scsi_debug/ndelay >/dev/null
  # The disk's new node, found the same way as at the start.
  udevadm settle 2>/dev/null || sleep 2
  D=/dev/$(basename "$(ls -d "/sys/bus/scsi/devices/$hctl/block/"* 2>/dev/null | head -1)")
  echo "disk is now $D" >>"$d/out.txt"
}
reconnect_run sg
check reconnect-sg-found grep -q "reconnects 1 " "$W/img-rc-sg/out.txt"
check reconnect-sg-finished grep -q "^rc=0" "$W/img-rc-sg/out.txt"
check reconnect-sg-map img_check img-rc-sg exact
reconnect_run read
check reconnect-read-found grep -q "reconnects 1 " "$W/img-rc-read/out.txt"
check reconnect-read-map img_check img-rc-read near
$SUDO chown -R "$(id -u):$(id -g)" "$W"

echo "scsitest: $pass passed, $fail failed (work dir $W)"
[[ $fail -eq 0 ]]
