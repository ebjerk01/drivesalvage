#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# archivemulti: batch archiving with several drives at once (docs/ARCHIVE.md,
# "Several drives at once") on three DSTEST virtual drives (vhba), each fed
# its own queue of discs:
#
#   drive A   FAMILY (a DVD), then WEDDING (a DVD)
#   drive B   FAMILY at the same moment as drive A (read once: the other
#             drive skips it as a duplicate); then the drive goes away and
#             needs attention while A and C go on
#   drive C   FILM (a DVD reporting CSS: refused with --protection skip),
#             CHRISTMAS (a DVD with replayed damage), HOLIDAY (a photo CD-R)
#
# from a preset saved in the library, then checks the catalogue, the batch
# report (JSON, text, HTML), the `batch_ended` line, the `drive` of every
# progress line, and a second batch on two drives with --max-discs 1.
#
#   DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/archivemulti.sh [WORKDIR]
#
# Drives are served by a vdrive daemon of its own (XDG_RUNTIME_DIR and
# XDG_STATE_HOME under WORKDIR), never the user's; every drive is given by
# its path (--drive), checked to have the vendor DSTEST first. Needs vhba,
# python3, xorriso and ImageMagick (magick or convert). Prints PASS/FAIL
# lines; exit status 0 when all passed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"
DS=$VTEST_BIN

W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/archivemulti.XXXXXX")}
mkdir -p "$W"
W=$(cd "$W" && pwd)
pass=0 fail=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
ko() { echo "FAIL  $*"; fail=$((fail + 1)); }
check() { # NAME COMMAND...
  local n=$1; shift
  if "$@" >"$W/check-$n.log" 2>&1; then ok "$n"; else ko "$n (see $W/check-$n.log)"; tail -5 "$W/check-$n.log"; fi
}
for t in python3 xorriso; do
  command -v "$t" >/dev/null || { echo "archivemulti: $t is needed" >&2; exit 2; }
done
IM=$(command -v magick || command -v convert) || { echo "archivemulti: ImageMagick is needed" >&2; exit 2; }

export XDG_RUNTIME_DIR=$W/run XDG_STATE_HOME=$W/state XDG_CACHE_HOME=$W/cache XDG_CONFIG_HOME=$W/config
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
chmod 700 "$XDG_RUNTIME_DIR"
run_pid=
cleanup() {
  [[ -n $run_pid ]] && kill "$run_pid" 2>/dev/null
  "$DS" vdrive unmount --all --force >/dev/null 2>&1
  "$DS" vdrive daemon --stop >/dev/null 2>&1
}
trap cleanup EXIT

# ---- Test discs -------------------------------------------------------------
photos() { # DIR COUNT SEED DATE
  mkdir -p "$1"
  for ((i = 0; i < $2; i++)); do
    "$IM" -seed $(($3 + i)) -size 320x240 plasma: -quality 85 "$1/IMG_$((1000 + i)).JPG" 2>/dev/null
  done
  touch -d "$4" "$1"/*.JPG
}
mkiso() { # IMAGE VOLID DIR
  xorriso -as mkisofs -quiet -R -J -V "$2" -o "$1" "$3" 2>>"$W/mkisofs.log"
}
random_file() { # FILE MiB SEED
  mkdir -p "$(dirname "$1")"
  python3 - "$1" "$2" "$3" <<'EOF'
import random, sys
r = random.Random(int(sys.argv[3]))
with open(sys.argv[1], "wb") as f:
    for _ in range(int(sys.argv[2])):
        f.write(r.randbytes(1 << 20))
EOF
}
damage_map() { # IMAGE FILE_IN_IMAGE MAP: 8 bad sectors in the middle of the file
  python3 - "$@" <<'EOF'
import sys
image, file, out = sys.argv[1:4]
data = open(image, "rb").read()
src = open(file, "rb").read()
mid = len(src) // 2
at = data.find(src[mid:mid + 4096])
assert at >= 0, "file not found in the image"
lba, n, size = at // 2048 + 1, 8, len(data)
with open(out, "w") as f:
    f.write("# Mapfile\n0x0 +\n")
    f.write(f"0x0 0x{lba * 2048:x} +\n0x{lba * 2048:x} 0x{n * 2048:x} -\n")
    f.write(f"0x{(lba + n) * 2048:x} 0x{size - (lba + n) * 2048:x} +\n")
EOF
}
S=$W/src
photos "$S/family/PHOTOS" 4 10 "2001-06-01 12:00"
random_file "$S/family/HOME.MPG" 48 1
mkiso "$W/family.iso" FAMILY_2001 "$S/family"
photos "$S/wedding/PHOTOS" 3 30 "2006-05-20 16:30"
random_file "$S/wedding/VIDEO.MPG" 6 2
mkiso "$W/wedding.iso" WEDDING_2006 "$S/wedding"
random_file "$S/film/VIDEO_TS/VTS_01_1.VOB" 6 3
mkiso "$W/film.iso" FILM "$S/film"
photos "$S/scratched/DCIM" 2 60 "2008-12-24 18:00"
random_file "$S/scratched/CLIP.MPG" 8 4
mkiso "$W/scratched.iso" CHRISTMAS_2008 "$S/scratched"
damage_map "$W/scratched.iso" "$S/scratched/CLIP.MPG" "$W/scratched.map"
photos "$S/holiday/DCIM" 3 70 "2004-07-15 14:00"
mkiso "$W/holiday.iso" HOLIDAY_2004 "$S/holiday"
photos "$S/notes/SCANS" 2 90 "2012-01-01 09:00"
mkiso "$W/notes.iso" NOTES_2012 "$S/notes"
photos "$S/recipes/SCANS" 2 95 "2013-01-01 09:00"
mkiso "$W/recipes.iso" RECIPES_2013 "$S/recipes"
for f in family wedding film scratched holiday notes recipes; do
  [[ -s $W/$f.iso ]] || { echo "archivemulti: could not make $f.iso (see $W/mkisofs.log)" >&2; exit 2; }
done

# ---- Three drives ---------------------------------------------------------------
mount_drive() { # NAME IMAGE MOUNT-OPTIONS... -> sets SR_NAME, N_NAME
  local name=$1 image=$2; shift 2
  "$DS" vdrive mount "$image" "$@" --vendor DSTEST --json >"$W/mount-$name.json" 2>"$W/mount-$name.err" ||
    { echo "archivemulti: no virtual drive $name:" >&2; cat "$W/mount-$name.err" >&2; exit 2; }
  local sr n
  sr=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["block"])' "$W/mount-$name.json")
  n=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["drive"])' "$W/mount-$name.json")
  [[ $sr == /dev/sr* && $(tr -d ' ' <"/sys/class/block/${sr#/dev/}/device/vendor") == DSTEST ]] ||
    { echo "archivemulti: $sr is not a DSTEST drive" >&2; exit 3; }
  printf -v "SR_$name" %s "$sr"
  printf -v "N_$name" %s "$n"
  echo "drive $name: $sr (vdrive $n)"
}
mount_drive A "$W/family.iso" --media dvd
mount_drive B "$W/family.iso" --media dvd
mount_drive C "$W/film.iso" --media dvd --dvd-copyright css
LIB=$W/LIB
jq_py() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); $1" "${@:2}"; }

# The preset the batch starts from.
check preset-save "$DS" archive preset save "$LIB" "Three drives" --passes 2 --protection skip \
  --max-failures 2 --description "the vtest's box"
check preset-show bash -c "'$DS' archive preset show '$LIB' 'three drives' --json | python3 -c 'import json,sys; p=json.load(sys.stdin)[\"result\"]; assert p[\"passes\"]==2 and p[\"protection\"]==\"skip\", p'"
check unknown-vendor-refused bash -c "! '$DS' archive run --drives all --drive-vendor NO-SUCH --library '$LIB' >/dev/null 2>&1"

# ---- Run 1: three drives, each fed its own queue -------------------------------------
# Each queue is the discs loaded after the drive's 1st, 2nd... eject.
QA=("$W/wedding.iso --media dvd")
QB=()
QC=("$W/scratched.iso --media dvd --replay $W/scratched.map" "$W/holiday.iso --media cdr")
ejects() { # DRIVE: its "ejected" lines so far
  grep '"type":"ejected"' "$W/run1.jsonl" 2>/dev/null | grep -c "\"drive\":\"$1\""
}
"$DS" archive run --drive "$SR_A" --drive "$SR_B" --drive "$SR_C" --library "$LIB" \
  --preset "Three drives" --name "Attic box" --notes "three drives at once" --wait 45 \
  --progress jsonl >"$W/run1.jsonl" 2>"$W/run1.err" &
run_pid=$!
fa=0 fc=0 gone=
while kill -0 "$run_pid" 2>/dev/null; do
  if (($(ejects "$SR_A") > fa && fa < ${#QA[@]})); then
    sleep 0.5
    # shellcheck disable=SC2086
    "$DS" vdrive load "$N_A" ${QA[$fa]} >>"$W/load.log" 2>&1
    fa=$((fa + 1))
  fi
  if (($(ejects "$SR_C") > fc && fc < ${#QC[@]})); then
    sleep 0.5
    # shellcheck disable=SC2086
    "$DS" vdrive load "$N_C" ${QC[$fc]} >>"$W/load.log" 2>&1
    fc=$((fc + 1))
  fi
  # Drive B goes away after its first disc: it must need attention, and
  # the other drives must go on.
  if [[ -z $gone ]] && (($(ejects "$SR_B") > 0)); then
    sleep 0.5
    "$DS" vdrive unmount "$N_B" --force >>"$W/load.log" 2>&1
    gone=1
    echo "drive B removed"
  fi
  sleep 0.2
done
wait "$run_pid"
echo "run 1: exit $? (1: a drive needs attention)"
run_pid=
grep '"type":"result"' "$W/run1.jsonl" >"$W/run1.result"
grep '"type":"batch_ended"' "$W/run1.jsonl" >"$W/run1.ended"

check run1-summary python3 - "$W/run1.result" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
print(json.dumps(r, indent=1))
got = sorted(d["label"] for d in r["archived"])
assert got == ["CHRISTMAS_2008", "FAMILY_2001", "HOLIDAY_2004", "WEDDING_2006"], got
st = {d["label"]: d["state"] for d in r["archived"]}
assert st["CHRISTMAS_2008"] == "damaged", st
assert [d["label"] for d in r["refused"]] == ["FILM"], r["refused"]
assert len(r["skipped"]) == 1 and r["skipped"][0]["label"] == "FAMILY_2001", r["skipped"]
assert not r["failed"], r["failed"]
EOF
check duplicate-read-once python3 - "$W/run1.jsonl" "$SR_A" "$SR_B" <<'EOF'
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1])]
skip = [l for l in lines if l["type"] == "skipped" and l["label"] == "FAMILY_2001"]
assert len(skip) == 1 and skip[0]["outcome"] == "duplicate", skip
r = skip[0]["reason"]
assert "being read in" in r or "already archived" in r, r
reads = {l["drive"] for l in lines if l["type"] == "disc_done" and l["label"] == "FAMILY_2001"}
assert len(reads) == 1 and reads | {skip[0]["drive"]} == set(sys.argv[2:4]), (reads, skip)
print("FAMILY read in", reads, "; skipped in", skip[0]["drive"], ":", r)
EOF
check every-line-has-drive python3 - "$W/run1.jsonl" "$SR_A" "$SR_B" "$SR_C" <<'EOF'
import json, sys
drives = set(sys.argv[2:])
n = 0
for l in open(sys.argv[1]):
    v = json.loads(l)
    assert "drive" in v, v
    if v["type"] in ("batch_started", "batch_ended", "result"):
        assert v["drive"] is None, v
    else:
        assert v["drive"] in drives, v
    n += 1
found = [json.loads(l) for l in open(sys.argv[1]) if '"drive_found"' in l]
assert len(found) == 3 and all(f["vendor"] == "DSTEST" for f in found), found
print(n, "lines, each with its drive")
EOF
check protection-refused python3 - "$W/run1.jsonl" "$SR_C" <<'EOF'
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1])]
p = [l for l in lines if l["type"] == "protection" and l["label"] == "FILM"]
assert len(p) == 1 and p[0]["status"] == "protected" and p[0]["refused"], p
assert "CSS" in p[0]["system"] and p[0]["drive"] == sys.argv[2], p
w = [l for l in lines if l["type"] == "protection" and l["label"] == "WEDDING_2006"]
assert w and w[0]["status"] == "not-protected" and not w[0]["refused"], w
assert any(l["type"] == "refused" and l["label"] == "FILM" for l in lines)
EOF
check drive-b-attention python3 - "$W/run1.jsonl" "$SR_B" <<'EOF'
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1])]
a = [l for l in lines if l["type"] == "attention"]
assert len(a) == 1 and a[0]["drive"] == sys.argv[2], a
d = [l for l in lines if l["type"] == "drive_done"]
assert len(d) == 3 and sum(x["attention"] for x in d) == 1, d
EOF
check batch-ended-event python3 - "$W/run1.ended" "$LIB" "$SR_B" <<'EOF'
import json, os, sys
e = json.load(open(sys.argv[1]))
print(json.dumps(e, indent=1))
assert e["event_version"] == 1 and e["drive"] is None and e["kind"] == "run"
assert e["name"] == "Attic box" and e["library"] == sys.argv[2]
c = e["counts"]
assert (c["done"], c["done_with_errors"], c["refused"], c["duplicates"], c["failed"]) == (3, 1, 1, 1, 0), c
assert e["discs"] == sum(c.values()) == 6, e
assert [a["drive"] for a in e["attention"]] == [sys.argv[3]], e["attention"]
assert e["reason"] == "no new disc arrived", e["reason"]
assert len(e["drives"]) == 3 and e["started"] and e["ended"]
assert os.path.isfile(e["report"]) and os.path.isfile(e["report_html"])
assert e["software"].startswith("drivesalvage ")
EOF
BATCH=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["batch"])' "$W/run1.ended")
check batch-report python3 - "$LIB" "$BATCH" <<'EOF'
import hashlib, json, os, sys
lib, bid = sys.argv[1:3]
r = json.load(open(f"{lib}/batches/{bid}.json"))
assert r["name"] == "Attic box" and r["notes"] == "three drives at once", r
assert r["preset"] == "Three drives" and r["settings"]["protection"] == "skip", r["settings"]
assert r["settings"]["max_failures"] == 2 and r["settings"]["passes"] == 2
assert len(r["drives"]) == 3
for d in r["drives"]:
    assert d["vendor"] == "DSTEST" and d["model"] and d["firmware"], d
assert sum(1 for d in r["drives"] if d.get("attention")) == 1
assert len(r["discs"]) == 6, [d["label"] for d in r["discs"]]
n = 0
for d in r["discs"]:
    if d["outcome"] in ("done", "done-with-errors"):
        # The hash is of the image's data file (the .iso, or a CD's .bin),
        # as the folder's .sha256 file names it.
        folder = os.path.join(lib, d["folder"])
        sums = [f for f in os.listdir(folder) if f.endswith(".sha256")]
        h, name = open(os.path.join(folder, sums[0])).read().split()[:2]
        data = hashlib.sha256(open(os.path.join(folder, name), "rb").read()).hexdigest()
        assert d["image_sha256"] == h == data, (d["label"], name)
        assert d["protection"]["status"] == "not-protected", d
        n += 1
film = [d for d in r["discs"] if d["label"] == "FILM"][0]
assert film["outcome"] == "refused" and film["protection"]["status"] == "protected", film
print(n, "image hashes equal the images")
EOF
check report-html python3 - "$LIB/batches/$BATCH.html" <<'EOF'
import sys
from html.parser import HTMLParser
t = open(sys.argv[1], encoding="utf-8").read()
assert "<script" not in t.lower() and "Attic box" in t and "FILM" in t
VOID = {"meta", "br", "hr", "link"}
class P(HTMLParser):
    def __init__(self): super().__init__(); self.stack = []
    def handle_starttag(self, tag, a):
        if tag not in VOID: self.stack.append(tag)
    def handle_endtag(self, tag):
        assert self.stack and self.stack[-1] == tag, (tag, self.stack[-5:])
        self.stack.pop()
p = P(); p.feed(t); p.close(); assert not p.stack, p.stack
EOF
check report-text grep -q "Attic box" "$LIB/batches/$BATCH.txt"
check catalogue python3 - "$LIB" <<'EOF'
import glob, json, sys
lib = sys.argv[1]
idx = json.load(open(f"{lib}/catalogue/index.json"))
labels = sorted(d["label"] for d in idx["discs"])
assert labels == ["CHRISTMAS_2008", "FAMILY_2001", "HOLIDAY_2004", "WEDDING_2006"], labels
entries = [json.load(open(p)) for p in glob.glob(f"{lib}/catalogue/discs/*.json")]
assert len(entries) == 4
for e in entries:
    p = e.get("protection")
    assert p and p["status"] == "not-protected", (e["label"], p)
EOF
check batches-list bash -c "'$DS' archive batches '$LIB' --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; assert len(r)==1 and r[0][\"id\"]==\"$BATCH\", r'"
check batch-show bash -c "'$DS' archive batch show '$LIB' '${BATCH:0:8}' | grep -q 'DSTEST'"

# ---- Run 2: two drives, --max-discs 1 ------------------------------------------
"$DS" vdrive load "$N_A" "$W/notes.iso" --media cdr >>"$W/load.log" 2>&1
"$DS" vdrive load "$N_C" "$W/recipes.iso" --media cdr >>"$W/load.log" 2>&1
sleep 2
"$DS" archive run --drive "$SR_A" --drive "$SR_C" --library "$LIB" --max-discs 1 --wait 30 \
  --name "Limit" --json >"$W/run2.json" 2>"$W/run2.err"
check max-discs jq_py 'r=d["result"]; assert len(r["archived"])==1 and r["ended"]=="1 disc done" and not r["failed"], r' "$W/run2.json"
check max-discs-report bash -c "'$DS' archive batches '$LIB' --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; l=[b for b in r if b[\"name\"]==\"Limit\"]; assert len(r)==2 and l and l[0][\"counts\"][\"done\"]==1 and l[0][\"reason\"]==\"1 disc done\", r'"

echo "archivemulti: $pass passed, $fail failed (work folder $W)"
((fail == 0))
