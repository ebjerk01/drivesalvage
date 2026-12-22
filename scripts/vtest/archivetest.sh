#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# archivetest: batch disc archiving (`drivesalvage archive`) end to end on a
# DSTEST virtual drive (vhba), fed disc after disc like a person with a box of
# CDs and DVDs:
#
#   run 1   a photo CD-R, a DVD with photos and a video, a two-session CD-R
#           (burned on a virtual recorder), an audio CD, the photo CD again
#           (a duplicate), and a DVD with replayed damage in a video;
#   run 2   `archive retry`: a complete disc is refused, the damaged one, now
#           without damage, is finished;
#   run 3   a large DVD stopped with Ctrl-C mid-read, then resumed;
#   run 4   a damaged DVD whose time budget runs out;
#   then    rebuild (identical index), HTML export (parsed, thumbnails
#           present), CSV, search, duplicates and notes.
#
#   DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/archivetest.sh [WORKDIR]
#
# Drives are served by a vdrive daemon of its own (XDG_RUNTIME_DIR and
# XDG_STATE_HOME under WORKDIR), never the user's. Needs vhba, python3,
# xorriso and ImageMagick (magick or convert). Prints PASS/FAIL lines;
# exit status 0 when all passed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"
DS=$VTEST_BIN

W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/archivetest.XXXXXX")}
mkdir -p "$W"
W=$(cd "$W" && pwd)
pass=0 fail=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
ko() { echo "FAIL  $*"; fail=$((fail + 1)); }
check() { # NAME COMMAND...
  local n=$1; shift
  if "$@" >"$W/check-$n.log" 2>&1; then ok "$n"; else ko "$n (see $W/check-$n.log)"; tail -5 "$W/check-$n.log"; fi
}
for t in python3 xorriso eject; do
  command -v "$t" >/dev/null || { echo "archivetest: $t is needed" >&2; exit 2; }
done
IM=$(command -v magick || command -v convert) || { echo "archivetest: ImageMagick is needed" >&2; exit 2; }

# A private vdrive daemon.
export XDG_RUNTIME_DIR=$W/run XDG_STATE_HOME=$W/state XDG_CACHE_HOME=$W/cache XDG_CONFIG_HOME=$W/config
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
chmod 700 "$XDG_RUNTIME_DIR"
run_pid=
cleanup() {
  [[ -n $run_pid ]] && kill "$run_pid" 2>/dev/null
  "$DS" vdrive unmount --all --force >/dev/null 2>&1
  "$DS" vdrive daemon --stop >/dev/null 2>&1
  [[ -n ${VTEST_PID:-} ]] && vtest_stop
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
damage_map() { # IMAGE FILE_IN_IMAGE MAP [SECTORS]: bad sectors in the middle of the file
  python3 - "$@" <<'EOF'
import sys
image, file, out = sys.argv[1:4]
n = int(sys.argv[4]) if len(sys.argv) > 4 else 8
data = open(image, "rb").read()
src = open(file, "rb").read()
mid = len(src) // 2
at = data.find(src[mid:mid + 4096])
assert at >= 0, "file not found in the image"
lba = at // 2048 + 1
size = len(data)
with open(out, "w") as f:
    f.write("# Mapfile\n0x0 +\n")
    f.write(f"0x0 0x{lba * 2048:x} +\n0x{lba * 2048:x} 0x{n * 2048:x} -\n")
    f.write(f"0x{(lba + n) * 2048:x} 0x{size - (lba + n) * 2048:x} +\n")
print(lba)
EOF
}

mkdir -p "$W/src"
S=$W/src
photos "$S/holiday/DCIM/100CANON" 6 10 "2004-07-15 14:00"
printf 'Summer holiday, Lofoten.\n' >"$S/holiday/README.TXT"
mkiso "$W/holiday.iso" HOLIDAY_2004 "$S/holiday"
photos "$S/wedding/PHOTOS" 4 40 "2006-05-20 16:30"
random_file "$S/wedding/VIDEO.MPG" 12 1
mkiso "$W/wedding.iso" WEDDING_2006 "$S/wedding"
photos "$S/scratched/DCIM" 2 60 "2008-12-24 18:00"
random_file "$S/scratched/CLIP.MPG" 8 2
mkiso "$W/scratched.iso" CHRISTMAS_2008 "$S/scratched"
damage_map "$W/scratched.iso" "$S/scratched/CLIP.MPG" "$W/scratched.map" >/dev/null
random_file "$S/big/ARCHIVE.BIN" 160 3
mkiso "$W/big.iso" BIG_ARCHIVE "$S/big"
random_file "$S/budget/FILM.MPG" 64 4
mkiso "$W/budget.iso" SLOW_DISC "$S/budget"
damage_map "$W/budget.iso" "$S/budget/FILM.MPG" "$W/budget.map" 2000 >/dev/null
head -c $((2352 * 1200)) /dev/urandom >"$W/audio.bin"
printf 'FILE "audio.bin" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:08:00\n' >"$W/audio.cue"
for f in holiday wedding scratched big budget; do
  [[ -s $W/$f.iso ]] || { echo "archivetest: could not make $f.iso (see $W/mkisofs.log)" >&2; exit 2; }
done
# A two-session CD-R, burned on a virtual recorder (as burntest does).
photos "$S/multi1/SESSION1" 2 80 "2010-03-01 10:00"
mkiso "$W/multi1.iso" PICTURE_CD "$S/multi1"
multi=
if vtest_start --recorder cd-r --save "$W/multi"; then
  id=$("$DS" burn "$VTEST_SR" --info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["identity"])')
  "$DS" burn "$VTEST_SR" "$W/multi1.iso" --multisession --write --confirm "$id" --json >"$W/multi-1.log" 2>&1
  nwa=$("$DS" burn "$VTEST_SR" --info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["drive"]["next_writable"])')
  "$DS" burn "$VTEST_SR" "$W/multi1.iso" --append-at "$nwa" --write --confirm "$id" --json >"$W/multi-2.log" 2>&1
  vtest_stop
  grep -q 'REM SESSION 02' "$W/multi.cue" 2>/dev/null && multi=$W/multi.cue
fi
[[ -n $multi ]] && ok "two-session CD-R burned" || ko "two-session CD-R not made (see $W/multi-*.log)"

# ---- The drive ----------------------------------------------------------------
"$DS" vdrive mount "$W/holiday.iso" --media cdr --vendor DSTEST --json >"$W/mount.json" 2>"$W/mount.err" ||
  { echo "archivetest: no virtual drive:" >&2; cat "$W/mount.err" >&2; exit 2; }
SR=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["block"])' "$W/mount.json")
N=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["drive"])' "$W/mount.json")
[[ $(tr -d ' ' <"/sys/class/block/${SR#/dev/}/device/vendor") == DSTEST ]] ||
  { echo "archivetest: $SR is not a DSTEST drive" >&2; exit 3; }
echo "drive $N: $SR"
LIB=$W/LIB
load() { "$DS" vdrive load "$N" "$@" >>"$W/load.log" 2>&1; }
# After a run with --no-eject the tray is closed and locked by udev:
# util-linux eject opens it (as the batch's own eject falls back to).
open_tray() { eject "$SR" >/dev/null 2>&1 || true; }

# run_fed LOG DISC... -- ARCHIVE ARGS: runs `archive ARGS` in the background
# and loads the next disc each time the tray opens. A DISC is "IMAGE[,OPTIONS]".
run_fed() {
  local log=$1; shift
  local discs=()
  while [[ $1 != -- ]]; do discs+=("$1"); shift; done
  shift
  "$DS" archive "$@" --progress jsonl >"$W/$log.jsonl" 2>"$W/$log.err" &
  run_pid=$!
  local fed=0 opened
  while kill -0 "$run_pid" 2>/dev/null; do
    opened=$(grep -c '"type":"ejected"' "$W/$log.jsonl" 2>/dev/null)
    if ((opened > fed && fed < ${#discs[@]})); then
      sleep 0.5
      local d=${discs[$fed]}
      # shellcheck disable=SC2086
      load ${d%%,*} $( [[ $d == *,* ]] && echo "${d#*,}" | tr ',' ' ')
      fed=$((fed + 1))
    fi
    sleep 0.2
  done
  wait "$run_pid"
  local rc=$?
  run_pid=
  return $rc
}
jq_py() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); $1" "${@:2}"; }

# ---- Run 1: a box of discs ----------------------------------------------------------
feed=("$W/wedding.iso,--media,dvd")
[[ -n $multi ]] && feed+=("$multi")
feed+=("$W/audio.cue" "$W/holiday.iso,--media,cdr" "$W/scratched.iso,--media,dvd,--replay,$W/scratched.map")
ndiscs=$((1 + ${#feed[@]}))
run_fed run1 "${feed[@]}" -- run --drive "$SR" --library "$LIB" --passes 2 --max-discs "$ndiscs" --wait 60
echo "run 1: exit $?"
grep '"type":"result"' "$W/run1.jsonl" >"$W/run1.result"
check run1-summary python3 - "$W/run1.result" "$ndiscs" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
print(json.dumps(r, indent=1))
assert len(r["archived"]) == int(sys.argv[2]) - 1, "archived"
assert len(r["skipped"]) == 1 and "already archived" in r["skipped"][0]["reason"], "duplicate"
assert not r["failed"], "failed"
st = {d["label"]: d["state"] for d in r["archived"]}
assert st.pop("CHRISTMAS_2008") == "damaged", st
assert all(s == "complete" for s in st.values()), st
assert len(r["needs_another_pass"]) == 1
EOF
entry() { # LABEL -> path of its catalogue entry
  python3 - "$LIB" "$1" <<'EOF'
import json, sys, glob
for p in glob.glob(sys.argv[1] + "/catalogue/discs/*.json"):
    e = json.load(open(p))
    if e["label"] == sys.argv[2] and not e.get("copy_of"):
        print(p); break
EOF
}
same_files() { # LABEL SOURCE_DIR: every source file's sha256 is in the entry, intact
  python3 - "$(entry "$1")" "$2" <<'EOF'
import hashlib, json, os, sys
e = json.load(open(sys.argv[1]))
files = {f["path"].lstrip("/"): f for f in e["files"]}
src = sys.argv[2]
n = 0
for root, _, names in os.walk(src):
    for name in names:
        p = os.path.join(root, name)
        rel = os.path.relpath(p, src)
        f = files[rel]
        h = hashlib.sha256(open(p, "rb").read()).hexdigest()
        assert f["sha256"] == h and f["status"] == "intact", (rel, f)
        n += 1
assert n == e["file_count"], (n, e["file_count"])
print(n, "files equal their sources")
EOF
}
check holiday-files same_files HOLIDAY_2004 "$S/holiday"
check wedding-files same_files WEDDING_2006 "$S/wedding"
check holiday-cd-entry jq_py 'assert d["medium"]=="cd" and d["profile"]=="CD-R" and d["state"]=="complete" and len(d["thumbnails"])==6 and d["first_date"]=="2004-07-15" and d["image"].endswith(".cue"), d' "$(entry HOLIDAY_2004)"
check thumbnails-are-png bash -c "for f in '$LIB'/catalogue/thumbs/*/*.png; do head -c 8 \"\$f\" | od -c | grep -q 'P   N   G' || exit 1; done"
check wedding-dvd-entry jq_py 'assert d["medium"]=="dvd" and d["image"].endswith(".iso") and d["kinds"]["video"]==1, d' "$(entry WEDDING_2006)"
if [[ -n $multi ]]; then
  check multisession-entry jq_py 'assert len(d["sessions"])==2 and d["state"]=="complete" and d["image"].endswith(".ccd") and "2 sessions" in d["verdict"], d' "$(entry PICTURE_CD)"
fi
check audio-entry jq_py 'assert d["content"]=="audio" and len(d["audio_tracks"])==2 and d["image"].endswith(".cue") and d["state"]=="complete" and d["runs"]==1, d' "$(entry 'Audio CD')"
check damaged-entry jq_py 'assert d["state"]=="damaged" and d["damage"]["unreadable_sectors"]==8 and [f for f in d["files"] if f["path"].endswith("CLIP.MPG")][0]["status"]=="damaged", d' "$(entry CHRISTMAS_2008)"
check duplicate-skipped grep -q '"reason":"already archived as [0-9a-f]* (complete); skipped"' "$W/run1.jsonl"

# ---- Run 2: retry the damaged disc ---------------------------------------------
load "$W/holiday.iso" --media cdr
run_fed run2 "$W/scratched.iso,--media,dvd" -- retry --drive "$SR" --library "$LIB" --max-discs 2 --wait 60
grep '"type":"result"' "$W/run2.jsonl" >"$W/run2.result"
check retry-refuses-complete jq_py 'assert len(d["skipped"])==1 and "complete" in d["skipped"][0]["reason"], d' "$W/run2.result"
check retry-finishes jq_py 'assert len(d["archived"])==1 and d["archived"][0]["state"]=="complete" and not d["needs_another_pass"], d' "$W/run2.result"
check retried-files same_files CHRISTMAS_2008 "$S/scratched"

# ---- Run 3: Ctrl-C in the middle of a read, then resume ------------------------------
open_tray
load "$W/big.iso" --media dvd
"$DS" archive run --drive "$SR" --library "$LIB" --no-eject --max-discs 1 --wait 60 --progress jsonl >"$W/run3.jsonl" 2>"$W/run3.err" &
run_pid=$!
for _ in $(seq 600); do grep -q '"type":"progress"' "$W/run3.jsonl" 2>/dev/null && break; sleep 0.05; done
kill -INT "$run_pid"
wait "$run_pid"
run_pid=
grep '"type":"result"' "$W/run3.jsonl" >"$W/run3.result"
check interrupt-stops jq_py 'assert d["ended"]=="stopped" and not d["archived"], d' "$W/run3.result"
check interrupt-leaves-interrupted jq_py 'assert d["state"]=="interrupted", d["state"]' "$(entry BIG_ARCHIVE)"
"$DS" archive run --drive "$SR" --library "$LIB" --no-eject --max-discs 1 --wait 60 --json >"$W/run3b.json" 2>"$W/run3b.err"
check resume-completes jq_py 'r=d["result"]; assert len(r["archived"])==1 and r["archived"][0]["state"]=="complete", r' "$W/run3b.json"
check resume-same-disc jq_py 'assert d["runs"]==2 and d["state"]=="complete", d' "$(entry BIG_ARCHIVE)"
check resumed-files same_files BIG_ARCHIVE "$S/big"

# ---- Run 4: the time budget ---------------------------------------------------------
open_tray
load "$W/budget.iso" --media dvd --replay "$W/budget.map"
"$DS" archive run --drive "$SR" --library "$LIB" --no-eject --max-discs 1 --passes 99 --minutes 0.1 --wait 60 --json >"$W/run4.json" 2>"$W/run4.err"
check budget-sends-to-retry-list jq_py 'r=d["result"]; assert r["archived"][0]["state"]=="interrupted" and "time budget" in r["archived"][0]["verdict"], r' "$W/run4.json"

# ---- The catalogue ------------------------------------------------------------
cp "$LIB/catalogue/index.json" "$W/index.before"
rm -rf "$LIB/catalogue/discs" "$LIB/catalogue/index.json"
check rebuild "$DS" archive rebuild "$LIB"
check rebuild-identical cmp "$W/index.before" "$LIB/catalogue/index.json"
check list "$DS" archive list "$LIB"
check list-retry bash -c "'$DS' archive list '$LIB' --retry | grep -q 'SLOW_DISC'"
check search-photos-2004 bash -c "'$DS' archive search '$LIB' 2004 --type photo --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; assert len(r)==1 and len(r[0][\"files\"])==6, r'"
check search-file-name bash -c "'$DS' archive search '$LIB' clip.mpg | grep -q CHRISTMAS_2008"
hid=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$(entry HOLIDAY_2004)")
check note "$DS" archive note "$LIB" "$hid" "Grandma's photos" --title "Lofoten 2004"
check search-note bash -c "'$DS' archive search '$LIB' grandma | grep -q 'Lofoten 2004'"
check duplicates bash -c "'$DS' archive duplicates '$LIB' --json | python3 -c 'import json,sys; json.load(sys.stdin)'"
check export-html "$DS" archive export "$LIB" --html "$LIB/html"
check html-valid python3 - "$LIB/html" <<'EOF'
import os, sys
from html.parser import HTMLParser
VOID = {"meta", "img", "input", "br", "hr", "link"}
class P(HTMLParser):
    def __init__(self):
        super().__init__(); self.stack = []; self.imgs = []; self.links = []
    def handle_starttag(self, t, a):
        a = dict(a)
        if t == "img": self.imgs.append(a["src"])
        if t == "a": self.links.append(a["href"])
        if t not in VOID: self.stack.append(t)
    def handle_endtag(self, t):
        assert self.stack and self.stack[-1] == t, (t, self.stack[-5:])
        self.stack.pop()
d = sys.argv[1]
p = P(); p.feed(open(os.path.join(d, "index.html"), encoding="utf-8").read()); p.close()
assert not p.stack, p.stack
assert len(p.imgs) >= 10, p.imgs
for s in p.imgs: assert os.path.isfile(os.path.join(d, s)), s
from urllib.parse import unquote
for h in p.links: assert os.path.isfile(os.path.join(d, unquote(h))), h
print(len(p.imgs), "thumbnails,", len(p.links), "file links, all present; tags balanced")
EOF
check export-csv bash -c "'$DS' archive export '$LIB' --csv '$W/archive.csv' && python3 -c 'import csv,sys; r=list(csv.DictReader(open(sys.argv[1]))); assert any(x[\"path\"].endswith(\"IMG_1000.JPG\") for x in r), len(r)' '$W/archive.csv'"

echo "archivetest: $pass passed, $fail failed (work folder $W)"
((fail == 0))
