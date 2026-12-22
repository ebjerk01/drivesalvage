# SPDX-License-Identifier: GPL-3.0-or-later
# vtest library: start and stop drivesalvage virtual drives and data views for
# end-to-end tests. Source it from bash:  . scripts/vtest/lib.sh
#
#   vtest_start IMAGE [--replay STORE|MAP] [--media cd|cdr|dvd|bd] [--sample S]
#       Starts a DSTEST virtual drive (vhba) served in the foreground by a
#       background `drivesalvage vdrive mount --foreground`, waits until the
#       kernel has made its nodes, and sets VTEST_SR (/dev/srN), VTEST_SG
#       (/dev/sgN), VTEST_ADDR (H:C:I:L), VTEST_PID and VTEST_INFO (the ready
#       JSON). Returns non-zero with the reason on stderr if it cannot.
#   vtest_stop
#       Removes the drive (SIGTERM, waits up to 15 s, then SIGKILL).
#   vtest_data_start IMAGE [--replay ...] [--track N]
#       A data view (FUSE, no vhba): sets VTEST_FILE and VTEST_DATA_PID.
#   vtest_data_stop
#
# The binary is $DRIVESALVAGE, else `drivesalvage` on PATH. Every drive uses
# the INQUIRY vendor DSTEST, so udev keeps it off the desktop. Several drives:
# call vtest_start again after saving the variables; vtest_stop stops the
# last one, vtest_stop_pid PID any.

VTEST_BIN=${DRIVESALVAGE:-drivesalvage}
VTEST_TIMEOUT=${VTEST_TIMEOUT:-30}

_vtest_json() { # FILE KEY -> value of result.KEY
  python3 -c 'import json,sys
v=json.loads(open(sys.argv[1]).readline())["result"]
for k in sys.argv[2].split("."):
    v=v.get(k) if isinstance(v,dict) else None
print("" if v is None else v)' "$1" "$2"
}

_vtest_wait_ready() { # PID OUT ERR
  local pid=$1 out=$2 err=$3 i
  for ((i = 0; i < VTEST_TIMEOUT * 10; i++)); do
    if [[ -s $out ]]; then return 0; fi
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "vtest: drivesalvage exited before the device was ready:" >&2
      cat "$err" >&2
      return 1
    fi
    sleep 0.1
  done
  echo "vtest: timed out after ${VTEST_TIMEOUT}s waiting for the device" >&2
  cat "$err" >&2
  return 1
}

vtest_stop_pid() { # PID
  local pid=$1 i
  [[ -n $pid ]] || return 0
  kill -TERM "$pid" 2>/dev/null || return 0
  for ((i = 0; i < 150; i++)); do
    kill -0 "$pid" 2>/dev/null || { wait "$pid" 2>/dev/null; return 0; }
    sleep 0.1
  done
  echo "vtest: $pid did not stop; killing it" >&2
  kill -KILL "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
  return 0
}

vtest_start() { # IMAGE [drivesalvage vdrive mount options]
  local dir
  dir=$(mktemp -d "${TMPDIR:-/tmp}/vtest.XXXXXX") || return 1
  VTEST_DIR=$dir
  "$VTEST_BIN" vdrive mount "$@" --vendor DSTEST --foreground --json \
    >"$dir/ready.json" 2>"$dir/stderr" &
  VTEST_PID=$!
  _vtest_wait_ready "$VTEST_PID" "$dir/ready.json" "$dir/stderr" || {
    vtest_stop_pid "$VTEST_PID"; VTEST_PID=; return 1; }
  VTEST_INFO=$dir/ready.json
  VTEST_SR=$(_vtest_json "$VTEST_INFO" block)
  VTEST_SG=$(_vtest_json "$VTEST_INFO" generic)
  VTEST_ADDR=$(_vtest_json "$VTEST_INFO" address)
  export VTEST_SR VTEST_SG VTEST_ADDR VTEST_INFO VTEST_PID
}

vtest_stop() {
  vtest_stop_pid "${VTEST_PID:-}"
  VTEST_PID=
  [[ -n ${VTEST_DIR:-} ]] && rm -rf "$VTEST_DIR"
  VTEST_DIR=
}

vtest_data_start() { # IMAGE [drivesalvage vdrive data-mount options]
  local dir
  dir=$(mktemp -d "${TMPDIR:-/tmp}/vtest-data.XXXXXX") || return 1
  VTEST_DATA_DIR=$dir
  "$VTEST_BIN" vdrive data-mount "$@" --no-attach --foreground --json \
    >"$dir/ready.json" 2>"$dir/stderr" &
  VTEST_DATA_PID=$!
  _vtest_wait_ready "$VTEST_DATA_PID" "$dir/ready.json" "$dir/stderr" || {
    vtest_stop_pid "$VTEST_DATA_PID"; VTEST_DATA_PID=; return 1; }
  VTEST_FILE=$(_vtest_json "$dir/ready.json" file)
  export VTEST_FILE VTEST_DATA_PID
}

vtest_data_stop() {
  vtest_stop_pid "${VTEST_DATA_PID:-}"
  VTEST_DATA_PID=
  [[ -n ${VTEST_DATA_DIR:-} ]] && rm -rf "$VTEST_DATA_DIR"
  VTEST_DATA_DIR=
}
