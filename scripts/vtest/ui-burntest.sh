#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# ui-burntest: the app's Burn page, end to end, on DSTEST virtual recorders
# (`drivesalvage vdrive mount --recorder MEDIA --save BASE`), on a private
# headless Weston (never your display). The app runs with a fake device root
# (DRIVESALVAGE_UI_SYSROOT, so no real drive is listed), a private config
# with Settings › Writing on, and the burn test hooks of docs/UI.md
# ("For developers and testers"):
#
#   writing-off  Writing off: the dry run shows the plan, the hook cannot
#                press Write…, and the disc stays blank.
#   burn         dry run → identity typed → Write… → the question answered →
#                the write runs in a child process with live progress →
#                verify; the recorder's saved BASE.iso equals the source.
#   cancel       a larger ISO, Cancel pressed at 30 % of the write: the burn
#                stops and the disc is left appendable or finalized.
#   multi        a two-session CD-R (burned by the CLI, as burntest's
#                cdr-multi), saved as CUE/BIN, mounted read-only again and
#                backed up on the Disc backup page: 2 sessions, a CloneCD
#                export (.ccd).
#
#   scripts/vtest/ui-burntest.sh TARGET_DIR [WORKDIR] [SHOTS_DIR]
#
# TARGET_DIR holds debug/drivesalvage (the recorder) and
# debug/drivesalvage-ui. Needs vhba (docs/VTEST.md), weston, dbus-run-session,
# python3 and xorriso. Every device written to is checked to be a DSTEST
# VIRTUAL RECORDER first. Screenshots (26-burn-dryrun, 27-burn-done,
# 28-burn-cancelled, 29-backup-multisession) go to SHOTS_DIR when given.
# Exit status: 0 when nothing failed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tgt=$(cd "${1:?target dir}" && pwd)
export DRIVESALVAGE=$tgt/debug/drivesalvage
APP=$tgt/debug/drivesalvage-ui
# shellcheck source=lib.sh
. "$here/lib.sh"
DS=$VTEST_BIN
W=${2:-$(mktemp -d "${TMPDIR:-/tmp}/ui-burntest.XXXXXX")}
mkdir -p "$W" || exit 2
W=$(cd "$W" && pwd)
SHOTS=${3:-$W/shots}
mkdir -p "$SHOTS"
SHOTS=$(cd "$SHOTS" && pwd)
pass=0 fail=0
ok() { echo "PASS  $*"; pass=$((pass + 1)); }
bad() { echo "FAIL  $*"; fail=$((fail + 1)); }
check() {
  local name=$1
  shift
  if "$@" >"$W/$name.log" 2>&1; then ok "$name"; else bad "$name (log: $W/$name.log)"; fi
}
for t in python3 xorriso weston dbus-run-session "$DS" "$APP"; do
  command -v "$t" >/dev/null 2>&1 || { echo "ui-burntest: $t is needed" >&2; exit 2; }
done
[[ -w /dev/vhba_ctl ]] || { echo "ui-burntest: no write access to /dev/vhba_ctl" >&2; exit 2; }

# ---- The recorder ------------------------------------------------------------
guard() { # the device must be the recorder this script started
  local s=/sys/class/block/${VTEST_SR#/dev/}/device
  [[ $(tr -d ' ' <"$s/vendor") == DSTEST && $(cat "$s/model") == "VIRTUAL RECORDER"* ]] || {
    echo "ui-burntest: $VTEST_SR is not a DSTEST VIRTUAL RECORDER; stopping" >&2
    stop
    exit 3
  }
}
guard_ro() { # a read-only DSTEST drive (vdrive mount IMAGE)
  local s=/sys/class/block/${VTEST_SR#/dev/}/device
  [[ $(tr -d ' ' <"$s/vendor") == DSTEST ]] || {
    echo "ui-burntest: $VTEST_SR is not a DSTEST drive; stopping" >&2
    stop
    exit 3
  }
}
start() { # NAME MEDIA
  rm -f "$W/$1".{json,iso,cue,bin}
  vtest_start --recorder "$2" --save "$W/$1" || return 1
  guard
}
stop() { vtest_stop; }
info() { "$DS" burn "$VTEST_SR" --info "$@"; }

# ---- The app on a private Weston ---------------------------------------------
socket="ds-ui-burntest-$$"
weston --backend=headless --renderer=pixman --socket="$socket" --width=1400 --height=1600 \
  --idle-time=0 >"$W/weston.log" 2>&1 &
weston_pid=$!
cleanup() {
  [[ -n ${VTEST_PID:-} ]] && vtest_stop
  kill "$weston_pid" 2>/dev/null
  wait "$weston_pid" 2>/dev/null
}
trap cleanup EXIT
for _ in $(seq 50); do [[ -S $XDG_RUNTIME_DIR/$socket ]] && break; sleep 0.1; done
[[ -S $XDG_RUNTIME_DIR/$socket ]] || { echo "ui-burntest: weston did not start" >&2; exit 2; }

# A fake device root: no optical drive and no disk of this machine is listed.
mkdir -p "$W/root/sys/class/block" "$W/root/dev" "$W/root/run/udev/data"
settings() { # CONFIG_DIR allow_writing(true|false) [backup folder]
  mkdir -p "$1/drivesalvage"
  python3 - "$1/drivesalvage/settings.json" "$2" "${3:-}" <<'EOF'
import json, sys
s = {"allow_writing": sys.argv[2] == "true", "notify": False, "auto_eject": False}
if sys.argv[3]:
    s["backup_folder"] = sys.argv[3]
json.dump(s, open(sys.argv[1], "w"))
EOF
}
# app NAME PAGE CONFIG [VAR=value...]: one run of the app; it saves a
# screenshot NAME.png after DRIVESALVAGE_UI_SHOT_DELAY ms and quits. Its
# stderr goes to $W/NAME.app.log, its job folders to $W/NAME.state.
app() {
  local name=$1 page=$2 config=$3
  shift 3
  rm -rf "$W/$name.state"
  env -u DISPLAY WAYLAND_DISPLAY="$socket" GDK_BACKEND=wayland GSK_RENDERER=cairo \
    DRIVESALVAGE_UI_SYSROOT="$W/root" XDG_CONFIG_HOME="$config" XDG_STATE_HOME="$W/$name.state" \
    DRIVESALVAGE_UI_SIZE=1100x1300 DRIVESALVAGE_UI_PAGE="$page" \
    DRIVESALVAGE_UI_SCREENSHOT="$W/$name.png" "$@" \
    dbus-run-session -- "$APP" >"$W/$name.app.log" 2>&1
  # Only the numbered screenshots are kept.
  [[ -f $W/$name.png && $name == [0-9]* ]] && cp "$W/$name.png" "$SHOTS/$name.png"
  return 0
}
# job_result NAME: the burn command's final report from the app's work log.
job_result() {
  python3 - "$W/$1.state" <<'EOF'
import glob, json, sys
for f in sorted(glob.glob(sys.argv[1] + "/drivesalvage/jobs/burn-*/worklog.jsonl")):
    for line in open(f):
        d = json.loads(line).get("data")
        if isinstance(d, dict) and isinstance(d.get("result"), dict) and d["result"].get("type") == "result":
            print(json.dumps(d["result"]))
EOF
}

echo "ui-burntest in $W with $APP"

# ---- Sources -------------------------------------------------------------------
mkdir -p "$W/src/sub" "$W/bigsrc"
python3 - "$W/src" "$W/bigsrc" <<'EOF'
import os, sys
open(os.path.join(sys.argv[1], "photos.bin"), "wb").write(os.urandom(4_000_000))
open(os.path.join(sys.argv[1], "sub", "notes.txt"), "w").write("burned from the app\n" * 100)
open(os.path.join(sys.argv[2], "big.bin"), "wb").write(os.urandom(int(os.environ.get("UI_BURNTEST_BIG_MB", "120")) * 1_000_000))
EOF
xorriso -as mkisofs -quiet -R -J -V HOLIDAY_2024 -o "$W/holiday.iso" "$W/src" 2>"$W/mkisofs.log" &&
  xorriso -as mkisofs -quiet -R -J -V BIG_BACKUP -o "$W/big.iso" "$W/bigsrc" 2>>"$W/mkisofs.log" ||
  { echo "ui-burntest: xorriso -as mkisofs failed" >&2; exit 2; }
rm -rf "$W/bigsrc"
settings "$W/cfg-off" false
settings "$W/cfg-on" true

# ---- Writing off: the dry run only -----------------------------------------------
if start writing-off cd-r; then
  app writing-off burn "$W/cfg-off" DRIVESALVAGE_UI_BURN_DEVICE="$VTEST_SR" \
    DRIVESALVAGE_UI_BURN_SOURCE="$W/holiday.iso" DRIVESALVAGE_UI_BURN_CONFIRM=500 \
    DRIVESALVAGE_UI_SHOT_DELAY=6000
  check writing-off-refused grep -q 'burn hook: Write is not available' "$W/writing-off.app.log"
  check writing-off-no-job bash -c "! ls '$W/writing-off.state/drivesalvage/jobs/'burn-* >/dev/null 2>&1"
  check writing-off-still-blank bash -c "'$DS' burn '$VTEST_SR' --info | grep -q blank"
  stop
else
  bad "writing-off: recorder did not start"
fi

# ---- Dry run, then the write -----------------------------------------------------
if start burn cd-r; then
  id=$(info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["identity"])')
  echo "recorder $VTEST_SR, identity $id"
  # The dry run with Writing on: plan, identity and the entry to type it in.
  app 26-burn-dryrun burn "$W/cfg-on" DRIVESALVAGE_UI_BURN_DEVICE="$VTEST_SR" \
    DRIVESALVAGE_UI_BURN_SOURCE="$W/holiday.iso" DRIVESALVAGE_UI_SHOT_DELAY=6000
  check burn-dryrun-shot test -s "$W/26-burn-dryrun.png"
  check burn-dryrun-no-job bash -c "! ls '$W/26-burn-dryrun.state/drivesalvage/jobs/'burn-* >/dev/null 2>&1"
  check burn-dryrun-blank bash -c "'$DS' burn '$VTEST_SR' --info | grep -q blank"
  guard
  # The write, confirmed by the hook, and its end.
  app 27-burn-done burn "$W/cfg-on" DRIVESALVAGE_UI_BURN_DEVICE="$VTEST_SR" \
    DRIVESALVAGE_UI_BURN_SOURCE="$W/holiday.iso" DRIVESALVAGE_UI_BURN_CONFIRM=1500 \
    DRIVESALVAGE_UI_SHOT_DELAY="${UI_BURNTEST_DELAY:-45000}"
  job_result 27-burn-done >"$W/burn.result"
  check burn-child-process grep -q '"args":\["burn",' "$W/27-burn-done.state/drivesalvage/jobs.jsonl"
  check burn-identity-confirmed grep -q "\"--confirm\",\"$id\"" "$W/27-burn-done.state/drivesalvage/jobs.jsonl"
  check burn-live-progress bash -c "grep -c '^burn progress: Writing: [0-9]* of' '$W/27-burn-done.app.log' | grep -qv '^[01]$'"
  check burn-verify-progress grep -q '^burn progress: Reading back and comparing' "$W/27-burn-done.app.log"
  check burn-result python3 - "$W/burn.result" <<'EOF'
import json, sys
r = json.loads(open(sys.argv[1]).readline())
print(r.get("result"), r.get("error"))
o, v = r["outcome"], r.get("verify") or {}
assert o["completed"] and not o["cancelled"], "not completed"
assert v.get("ok"), "verify failed"
EOF
  stop
  check burn-saved-iso python3 - "$W/burn.iso" "$W/holiday.iso" <<'EOF'
import hashlib, sys
a, b = open(sys.argv[1], "rb").read(), open(sys.argv[2], "rb").read()
ha, hb = hashlib.sha256(a[:len(b)]).hexdigest(), hashlib.sha256(b).hexdigest()
print(f"source  {hb}  {len(b)} bytes\nsaved   {ha}  (first {len(b)} of {len(a)} bytes)")
if len(a) == len(b):
    print("saved file sha256 equals the source")
assert ha == hb, "the burned data differs from the source"
assert not a[len(b):].strip(b"\0"), "non-zero data after the source"
EOF
else
  bad "burn: recorder did not start"
fi

# ---- Cancel ------------------------------------------------------------------------
if start cancel cd-r; then
  app 28-burn-cancelled burn "$W/cfg-on" DRIVESALVAGE_UI_BURN_DEVICE="$VTEST_SR" \
    DRIVESALVAGE_UI_BURN_SOURCE="$W/big.iso" DRIVESALVAGE_UI_BURN_CONFIRM=1000 \
    DRIVESALVAGE_UI_BURN_CANCEL_AT=0.3 DRIVESALVAGE_UI_SHOT_DELAY="${UI_BURNTEST_CANCEL_DELAY:-60000}"
  job_result 28-burn-cancelled >"$W/cancel.result"
  check cancel-pressed grep -q '^burn hook: cancelling at' "$W/28-burn-cancelled.app.log"
  check cancel-stopped python3 - "$W/cancel.result" <<'EOF'
import json, sys
r = json.loads(open(sys.argv[1]).readline())
print(r.get("error") or r.get("result"))
o = r.get("outcome") or {}
assert "signal" in (r.get("error") or "") or o.get("cancelled"), "not stopped by the cancel"
EOF
  check cancel-defined-state bash -c "'$DS' burn '$VTEST_SR' --info | tee /dev/stderr | grep -Eq 'CD-R (appendable|finalized|.*session)'"
  stop
  check cancel-saved python3 - "$W/cancel.json" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))["disc"]
print({k: d.get(k) for k in ("finalized", "sessions", "tracks")})
assert d.get("sessions"), "no session on the disc"
EOF
else
  bad "cancel: recorder did not start"
fi

# ---- A two-session CD-R backed up on the Disc backup page ------------------------------
if start multi cd-r; then
  id=$(info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["identity"])')
  "$DS" burn "$VTEST_SR" "$W/holiday.iso" --multisession --write --confirm "$id" --json \
    >"$W/multi-1.result" 2>&1 || true
  guard
  nwa=$(info --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["drive"]["next_writable"])')
  "$DS" burn "$VTEST_SR" "$W/holiday.iso" --append-at "$nwa" --write --confirm "$id" --json \
    >"$W/multi-2.result" 2>&1 || true
  stop
  check multi-saved-cue grep -q 'REM SESSION 02' "$W/multi.cue"
  if vtest_start "$W/multi.cue"; then
    guard_ro
    # The read-only drive, and only it, in the fake root's /dev.
    ln -sf "$VTEST_SR" "$W/root/dev/${VTEST_SR#/dev/}"
    mkdir -p "$W/backups"
    settings "$W/cfg-backup" false "$W/backups"
    app 29-backup-multisession backup "$W/cfg-backup" DRIVESALVAGE_UI_ACTIONS=4000:win.start \
      DRIVESALVAGE_UI_SHOT_DELAY="${UI_BURNTEST_BACKUP_DELAY:-60000}"
    rm -f "$W/root/dev/${VTEST_SR#/dev/}"
    ls -R "$W/backups" >"$W/backups.list" 2>&1
    job=$(find "$W/backups" -mindepth 1 -maxdepth 1 -type d | head -1)
    check multi-backup-ccd bash -c "ls '$job'/*.ccd '$job'/*.img"
    check multi-backup-2-sessions bash -c "grep -q '^Sessions=2' '$job'/*.ccd &&
      grep '\"event\":\"job-end\"' '$job/worklog.jsonl' | grep -q '\"clean\":true.*2 sessions'"
    # Both sessions in the CloneCD image hold the burned ISO (the user data
    # of its raw Mode 1 sectors), and the extracted file equals the source.
    check multi-backup-data python3 - "$job" "$W/holiday.iso" "$W/src/photos.bin" <<'EOF'
import glob, re, sys
job, iso, photo = sys.argv[1:]
src = open(iso, "rb").read()
n = len(src) // 2048
img = open(glob.glob(job + "/*.img")[0], "rb")
ccd = open(glob.glob(job + "/*.ccd")[0]).read()
# Track starts: the PLBA of points 1..99.
starts = [int(p) for pt, p in re.findall(r"Point=0x([0-9a-f]{2})\n(?:.*\n)*?PLBA=(-?\d+)", ccd)
          if 1 <= int(pt, 16) <= 99]
print("track starts", starts)
assert len(starts) == 2, starts
for s in starts:
    img.seek(s * 2352)
    data = b"".join(img.read(2352)[16:2064] for _ in range(n))
    assert data == src, f"session at {s} differs from the ISO"
assert open(glob.glob(job + "/files/photos.bin")[0], "rb").read() == open(photo, "rb").read()
print("both sessions equal the ISO; files/photos.bin equals the source")
EOF
    vtest_stop
  else
    bad "multi: the saved disc did not mount"
  fi
else
  bad "multi: recorder did not start"
fi

echo "ui-burntest: $pass passed, $fail failed (logs in $W, screenshots in $SHOTS)"
((fail == 0))
