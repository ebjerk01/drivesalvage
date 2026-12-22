#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# servicetest: the opt-in background service (docs/SERVICE.md, docs/API.md)
# end to end on two DSTEST virtual drives (vhba):
#
#   1  discs inserted while the service runs start a batch on both drives
#      (the event stream, `service watch`, shows it);
#   2  a third disc in drive A, then `stop_drive` for drive B: B ends, A goes
#      on with a fourth disc;
#   3  `stop` in the middle of a large disc: the job ends "stopped";
#   4  a batch started through the API, then the service stopped (SIGTERM)
#      in the middle of its disc: the job is still queued in the state
#      file; started again, the service runs it and the disc is finished;
#   5  pause/resume intake, an unknown command, the socket's permissions;
#   6  with SERVICETEST_SHOTS=DIR and DRIVESALVAGE_UI (the app binary) and
#      weston: the Disc library page as the service's client mid-batch.
#
#   DRIVESALVAGE=target/debug/drivesalvage scripts/vtest/servicetest.sh [WORKDIR]
#
# The service runs as a plain process (`drivesalvage service run`), never
# through systemd: no unit is enabled. Drives, socket and state live under
# WORKDIR (its own XDG_RUNTIME_DIR, XDG_STATE_HOME, XDG_CONFIG_HOME); every
# drive is given by its path, checked to have the vendor DSTEST first.
# Alerts are off and the session bus is unset (no desktop notifications).
# Needs vhba, python3 and xorriso. Prints PASS/FAIL lines; exit status 0
# when all passed.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"
DS=$VTEST_BIN

W=${1:-$(mktemp -d "${TMPDIR:-/tmp}/servicetest.XXXXXX")}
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
  command -v "$t" >/dev/null || { echo "servicetest: $t is needed" >&2; exit 2; }
done

export XDG_RUNTIME_DIR=$W/run XDG_STATE_HOME=$W/state XDG_CACHE_HOME=$W/cache XDG_CONFIG_HOME=$W/config
unset DBUS_SESSION_BUS_ADDRESS DRIVESALVAGE_SERVICE_SOCKET DRIVESALVAGE_SERVICE_STATE
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
chmod 700 "$XDG_RUNTIME_DIR"
SOCK=$XDG_RUNTIME_DIR/drivesalvage/service.sock
STATE=$XDG_STATE_HOME/drivesalvage/service-state.json
svc_pid= watch_pid= weston_pid=
cleanup() {
  [[ -n $watch_pid ]] && kill "$watch_pid" 2>/dev/null
  [[ -n $svc_pid ]] && kill "$svc_pid" 2>/dev/null && wait "$svc_pid" 2>/dev/null
  [[ -n $weston_pid ]] && kill "$weston_pid" 2>/dev/null
  "$DS" vdrive unmount --all --force >/dev/null 2>&1
  "$DS" vdrive daemon --stop >/dev/null 2>&1
}
trap cleanup EXIT

# ---- Test discs -------------------------------------------------------------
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
disc() { # NAME MiB SEED
  random_file "$W/src/$1/DATA.BIN" "$2" "$3"
  printf '%s\n' "$1" >"$W/src/$1/README.TXT"
  xorriso -as mkisofs -quiet -R -J -V "$1" -o "$W/$1.iso" "$W/src/$1" 2>>"$W/mkisofs.log"
  [[ -s $W/$1.iso ]] || { echo "servicetest: could not make $1.iso" >&2; exit 2; }
}
disc ALPHA 2 1
disc BRAVO 2 2
disc CHARLIE 2 3
disc DELTA 2 4
disc BIG_ARCHIVE 160 5
disc SHOWCASE 400 6

# ---- Two drives, trays open -------------------------------------------------------
mount_drive() { # NAME IMAGE -> SR_NAME, N_NAME
  local name=$1 image=$2
  "$DS" vdrive mount "$image" --media dvd --vendor DSTEST --json >"$W/mount-$name.json" 2>"$W/mount-$name.err" ||
    { echo "servicetest: no virtual drive $name:" >&2; cat "$W/mount-$name.err" >&2; exit 2; }
  local sr n
  sr=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["block"])' "$W/mount-$name.json")
  n=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result"]["drive"])' "$W/mount-$name.json")
  [[ $sr == /dev/sr* && $(tr -d ' ' <"/sys/class/block/${sr#/dev/}/device/vendor") == DSTEST ]] ||
    { echo "servicetest: $sr is not a DSTEST drive" >&2; exit 3; }
  printf -v "SR_$name" %s "$sr"
  printf -v "N_$name" %s "$n"
  echo "drive $name: $sr (vdrive $n)"
}
mount_drive A "$W/ALPHA.iso"
mount_drive B "$W/BRAVO.iso"
"$DS" vdrive eject "$N_A" >>"$W/load.log" 2>&1
"$DS" vdrive eject "$N_B" >>"$W/load.log" 2>&1
load() { # N NAME
  sleep 0.5
  "$DS" vdrive load "$1" "$W/$2.iso" --media dvd >>"$W/load.log" 2>&1
}
LIB=$W/LIB
mkdir -p "$LIB"

# ---- The service --------------------------------------------------------------
cfg() { "$DS" service config set "$1" "$2" >>"$W/config.log" 2>&1; }
cfg library "$LIB"
cfg drives "$SR_A,$SR_B"
cfg idle-minutes 0.25
cfg poll-seconds 1
cfg alerts off
call() { "$DS" service call "$@"; }
start_service() {
  "$DS" service run >>"$W/service.log" 2>&1 &
  svc_pid=$!
  for _ in $(seq 100); do call hello >/dev/null 2>&1 && return 0; sleep 0.1; done
  echo "servicetest: the service did not answer:" >&2
  tail -20 "$W/service.log" >&2
  return 1
}
start_watch() { # FILE
  EVENTS=$1
  "$DS" service watch >>"$EVENTS" 2>>"$W/watch.err" &
  watch_pid=$!
  sleep 0.5
}
stop_watch() { [[ -n $watch_pid ]] && kill "$watch_pid" 2>/dev/null; wait "$watch_pid" 2>/dev/null; watch_pid=; }
# wait_n SECONDS N PYTHON-CONDITION-ON-l: waits for N event lines in $EVENTS
# that meet the condition; wait_ev: for one.
wait_n() {
  python3 - "$EVENTS" "$1" "$2" "$3" <<'EOF'
import json, sys, time
path, limit, n, cond = sys.argv[1], float(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
end = time.time() + limit
while time.time() < end:
    hits = []
    try:
        for line in open(path):
            try:
                l = json.loads(line)
            except ValueError:
                continue
            if eval(cond, {}, {"l": l}):
                hits.append(line.strip())
    except FileNotFoundError:
        pass
    if len(hits) >= n:
        print(hits[n - 1])
        sys.exit(0)
    time.sleep(0.2)
print("timed out waiting for", n, "x", cond)
sys.exit(1)
EOF
}
wait_ev() { wait_n "$1" 1 "$2"; }
ev_drive() { printf 'l.get("drive")=="%s"' "$1"; }
# disc_id LABEL: the id the batch gave the disc LABEL (its decision line).
disc_id() {
  wait_ev 60 "l['type']=='decision' and '/$1-' in l.get('folder','')" |
    python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])'
}

start_service || exit 1
start_watch "$W/events1.jsonl"
check socket-private bash -c "[[ \$(stat -c %a '$SOCK') == 600 && \$(stat -c %a '$(dirname "$SOCK")') == 700 ]]"
check hello bash -c "'$DS' service call hello | python3 -c 'import json,sys; v=json.load(sys.stdin); assert v[\"api_version\"]==1, v'"
check idle-status bash -c "'$DS' service call status | python3 -c 'import json,sys; v=json.load(sys.stdin); assert v[\"batch\"] is None and v[\"intake\"]==\"on\", v'"
check second-service-refused bash -c "! '$DS' service run >/dev/null 2>&1"

# ---- 1: discs inserted while it runs ------------------------------------------------
load "$N_A" ALPHA
load "$N_B" BRAVO
check disc-starts-job wait_ev 30 'l["type"]=="service" and l["event"]=="job_started" and l["job"]["source"]=="disc"'
check alpha-archived wait_ev 120 "l['type']=='disc_done' and l['label']=='ALPHA' and $(ev_drive "$SR_A")"
check bravo-archived wait_ev 120 "l['type']=='disc_done' and l['label']=='BRAVO' and $(ev_drive "$SR_B")"

# ---- 2: another disc in A; drive B stopped alone; A goes on ---------------------------
wait_n 60 1 "l['type']=='ejected' and $(ev_drive "$SR_A")" >/dev/null
load "$N_A" CHARLIE
check charlie-archived wait_ev 120 "l['type']=='disc_done' and l['label']=='CHARLIE'"
check stop-drive-b call stop_drive "{\"drive\":\"$SR_B\"}"
check drive-b-ended wait_ev 60 "l['type']=='drive_done' and $(ev_drive "$SR_B") and 'this drive only' in l.get('reason','')"
wait_n 60 2 "l['type']=='ejected' and $(ev_drive "$SR_A")" >/dev/null
load "$N_A" DELTA
check a-goes-on wait_ev 120 "l['type']=='disc_done' and l['label']=='DELTA' and $(ev_drive "$SR_A")"
check drive-b-no-new-disc bash -c "! grep -q '\"type\":\"disc\".*\"drive\":\"$SR_B\".*DELTA' '$EVENTS'"

# ---- 3: stop in the middle of a large disc ---------------------------------------------
wait_n 60 3 "l['type']=='ejected' and $(ev_drive "$SR_A")" >/dev/null
load "$N_A" BIG_ARCHIVE
BIG=$(disc_id BIG_ARCHIVE)
check big-reading wait_ev 60 "l['type']=='progress' and l.get('id')=='$BIG'"
check stop call stop
check job-stopped wait_ev 60 'l["type"]=="service" and l["event"]=="job_ended" and l["job"]["state"]=="stopped"'
check big-not-complete bash -c "! '$DS' archive list '$LIB' --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; sys.exit(0 if any(d[\"label\"]==\"BIG_ARCHIVE\" and d[\"state\"]==\"complete\" for d in r) else 1)'"

# ---- 4: a job through the API survives a restart --------------------------------------------
check api-start call start "{\"job\":\"restart-1\",\"drives\":[\"$SR_A\"]}"
check api-start-idempotent bash -c "'$DS' service call start '{\"job\":\"restart-1\",\"drives\":[\"$SR_A\"]}' | python3 -c 'import json,sys; v=json.load(sys.stdin); assert v[\"created\"] is False, v'"
check restart-job-reading wait_ev 60 "l['type']=='progress' and l.get('job')=='restart-1'"
kill -TERM "$svc_pid"
wait "$svc_pid"
echo "service stopped: exit $?"
svc_pid=
stop_watch
check job-kept-queued python3 - "$STATE" <<'EOF'
import json, sys
s = json.load(open(sys.argv[1]))
# Kept as it was (running): the next start queues it again.
q = [j for j in s["queue"] if j["id"] == "restart-1"]
assert q and q[0]["state"] == "running", s["queue"]
EOF
check socket-removed bash -c "[[ ! -e '$SOCK' ]]"
start_service || exit 1
start_watch "$W/events2.jsonl"
check restarted-job-done wait_ev 180 'l["type"]=="service" and l["event"]=="job_ended" and l["job"]["id"]=="restart-1" and l["job"]["state"]=="done"'
check big-complete bash -c "'$DS' archive list '$LIB' --json | python3 -c 'import json,sys; r=json.load(sys.stdin)[\"result\"]; assert any(d[\"label\"]==\"BIG_ARCHIVE\" and d[\"state\"]==\"complete\" for d in r), r'"
check history python3 - "$STATE" <<'EOF'
import json, sys
s = json.load(open(sys.argv[1]))
states = [(j["source"], j["state"]) for j in s["history"]]
assert ("disc", "stopped") in states and ("api", "done") in states, states
r = [j for j in s["history"] if j["id"] == "restart-1"]
assert r and r[0]["restarts"] == 1 and r[0]["state"] == "done", r
EOF

# ---- 5: intake, hostile input ---------------------------------------------------------
check pause call pause
check paused bash -c "'$DS' service call status | python3 -c 'import json,sys; assert json.load(sys.stdin)[\"intake\"]==\"paused\"'"
check resume call resume
check unknown-command bash -c "! '$DS' service call no_such_command >'$W/unknown.out' 2>&1 && grep -qi unknown '$W/unknown.out'"
check catalogue-search bash -c "'$DS' service call search '{\"words\":\"DELTA\"}' | grep -q DELTA"
check batches-listed bash -c "'$DS' service call batches | python3 -c 'import json,sys; v=json.load(sys.stdin); assert len(v)>=2, v'"

# ---- 6: the app as the service's client (screenshots) -----------------------------------------
if [[ -n ${SERVICETEST_SHOTS:-} && -x ${DRIVESALVAGE_UI:-} ]] && command -v weston >/dev/null; then
  mkdir -p "$SERVICETEST_SHOTS"
  # systemctl as the app would see it with the service switched on.
  printf '#!/bin/sh\ncase "$*" in *is-enabled*service*) echo enabled;; *is-active*service*) echo active;; *) echo disabled; exit 1;; esac\n' >"$W/systemctl"
  chmod +x "$W/systemctl"
  wsock="servicetest-$$"
  weston --backend=headless --renderer=pixman --socket="$wsock" --width=1400 --height=1600 \
    --idle-time=0 >"$W/weston.log" 2>&1 &
  weston_pid=$!
  for _ in $(seq 50); do [[ -S $XDG_RUNTIME_DIR/$wsock ]] && break; sleep 0.1; done
  shot() { # NAME VAR=value...
    local name=$1; shift
    env -u DISPLAY WAYLAND_DISPLAY="$wsock" GDK_BACKEND=wayland GSK_RENDERER=cairo \
      DRIVESALVAGE_SYSTEMCTL="$W/systemctl" DRIVESALVAGE_UI_SIZE=1100x1300 DRIVESALVAGE_UI_PAGE=library \
      DRIVESALVAGE_UI_LIBRARY="$LIB" DRIVESALVAGE_UI_LIBRARY_DRIVES="$SR_A,$SR_B" \
      DRIVESALVAGE_UI_SCREENSHOT="$SERVICETEST_SHOTS/$name.png" "$@" \
      dbus-run-session -- "$DRIVESALVAGE_UI" 2>>"$W/app.log" || true
  }
  load "$N_A" SHOWCASE
  SHOW=$(disc_id SHOWCASE)
  wait_ev 60 "l['type']=='progress' and l.get('id')=='$SHOW'" >/dev/null
  shot 40-library-service DRIVESALVAGE_UI_SHOT_DELAY=4000 DRIVESALVAGE_UI_LIBRARY_SCROLL=0
  shot 41-library-service-batch DRIVESALVAGE_UI_SHOT_DELAY=5000 DRIVESALVAGE_UI_LIBRARY_SCROLL=1300
  call stop >/dev/null 2>&1
  check screenshots bash -c "[[ -s '$SERVICETEST_SHOTS/40-library-service.png' && -s '$SERVICETEST_SHOTS/41-library-service-batch.png' ]]"
  kill "$weston_pid" 2>/dev/null; weston_pid=
fi

stop_watch
kill -TERM "$svc_pid" 2>/dev/null; wait "$svc_pid" 2>/dev/null; svc_pid=
echo "servicetest: $pass passed, $fail failed (work dir $W)"
((fail == 0))
