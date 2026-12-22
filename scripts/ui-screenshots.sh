#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Screenshots of every page of drivesalvage-ui on a private headless Weston
# (never the user's display), with demo data from examples/demo_data.rs.
# Usage: scripts/ui-screenshots.sh TARGET_DIR OUT_DIR [WIDTHxHEIGHT]
# TARGET_DIR holds debug/drivesalvage-ui and debug/examples/demo_data.
set -euo pipefail
tgt=${1:?target dir}; out=${2:?output dir}; size=${3:-1100x1300}
mkdir -p "$out"
work=$(mktemp -d /tmp/ds-ui-shots.XXXXXX)
trap 'kill ${weston_pid:-0} 2>/dev/null || true; rm -rf "$work"' EXIT
"$tgt/debug/examples/demo_data" "$work/demo" > "$work/demo.txt"
project=$(sed -n 's/^project: //p' "$work/demo.txt")
sysroot=$(sed -n 's/^sysroot: //p' "$work/demo.txt")
socket="ds-ui-shots-$$"
weston --backend=headless --renderer=pixman --socket="$socket" --width=1400 --height=1600 \
    --idle-time=0 >"$work/weston.log" 2>&1 &
weston_pid=$!
for _ in $(seq 50); do [[ -S "$XDG_RUNTIME_DIR/$socket" ]] && break; sleep 0.1; done
shot() { # name page [VAR=value...]
    local name=$1 page=$2; shift 2
    env -u DISPLAY WAYLAND_DISPLAY="$socket" GDK_BACKEND=wayland GSK_RENDERER=cairo \
        DRIVESALVAGE_UI_SYSROOT="$sysroot" XDG_CONFIG_HOME="$work/demo/config" XDG_STATE_HOME="$work/demo/state" \
        DRIVESALVAGE_UI_SIZE="${DRIVESALVAGE_UI_SIZE:-$size}" DRIVESALVAGE_UI_PAGE="$page" DRIVESALVAGE_UI_SCREENSHOT="$out/$name.png" \
        "$@" dbus-run-session -- "$tgt/debug/drivesalvage-ui" 2>>"$work/app.log" || true
}
shot 01-backup-result backup DRIVESALVAGE_UI_PROJECT="$project" DRIVESALVAGE_UI_SHOT_DELAY=6000
shot 02-rescue rescue DRIVESALVAGE_UI_RESCUE_SOURCE="$work/demo/usb-stick.img" DRIVESALVAGE_UI_SHOT_DELAY=4000
shot 03-images images DRIVESALVAGE_UI_OPEN="$(dirname "$project")/HOLIDAY_2024.iso" DRIVESALVAGE_UI_SHOT_DELAY=5000
shot 04-create create
shot 05-drives drives DRIVESALVAGE_UI_SELECT_FIRST=1
shot 06-worklog worklog
shot 07-settings settings
shot 08-backup-dark backup DRIVESALVAGE_UI_PROJECT="$project" DRIVESALVAGE_UI_SHOT_DELAY=6000 ADW_DEBUG_COLOR_SCHEME=prefer-dark
DRIVESALVAGE_UI_SIZE=420x800 shot 09-narrow images DRIVESALVAGE_UI_OPEN="$(dirname "$project")/HOLIDAY_2024.iso" DRIVESALVAGE_UI_SHOT_DELAY=5000
# A real job started from the UI (Ctrl+Return = win.start) and the about dialog.
shot 10-rescue-run rescue DRIVESALVAGE_UI_RESCUE_SOURCE="$work/demo/holiday.iso" \
    DRIVESALVAGE_UI_ACTIONS=2000:win.start DRIVESALVAGE_UI_SHOT_DELAY=8000
shot 11-about backup DRIVESALVAGE_UI_ACTIONS=1000:app.about
# Error correction: verify a copy of holiday.iso with two damaged areas.
ecc_image=$(sed -n 's/^ecc-image: //p' "$work/demo.txt")
shot 12-ecc-verify ecc DRIVESALVAGE_UI_ECC_IMAGE="$ecc_image" \
    DRIVESALVAGE_UI_ACTIONS=1500:win.start DRIVESALVAGE_UI_SHOT_DELAY=6000
shot 13-vdrives vdrives DRIVESALVAGE_UI_VDRIVE_IMAGE="$work/demo/holiday.iso"
# Diagnose a saved smartctl report of a (made-up) failing disk; image hashes.
shot 16-diagnose diagnose DRIVESALVAGE_UI_DIAGNOSE_FILES="$(sed -n 's/^diag-json: //p' "$work/demo.txt")" \
    DRIVESALVAGE_UI_SHOT_DELAY=3000
shot 17-images-hashes images DRIVESALVAGE_UI_OPEN="$(dirname "$project")/HOLIDAY_2024.iso" \
    DRIVESALVAGE_UI_IMAGES_HASH_MS=2500 DRIVESALVAGE_UI_SHOT_DELAY=6000
# Salvage the photo CD image with two damaged pictures (no PhotoRec).
shot 23-salvage salvage DRIVESALVAGE_UI_SALVAGE_IMAGE="$(sed -n 's/^salvage-image: //p' "$work/demo.txt")" \
    DRIVESALVAGE_UI_SALVAGE_RUN=1 DRIVESALVAGE_UI_SHOT_DELAY=6000
# Burn: the page with a source and the fake root's drives; no dry run (that
# would ask a drive; screenshots use no real or fake drive for it).
shot 24-burn burn DRIVESALVAGE_UI_BURN_SOURCE="$work/demo/holiday.iso" DRIVESALVAGE_UI_SHOT_DELAY=2500
shot 25-tape tape DRIVESALVAGE_UI_TAPE=1
# Real virtual drives (vhba) only with DS_SHOTS_VHBA=1: the app starts its
# own daemon in a private runtime dir, puts holiday.iso in a drive with
# vendor DSTEST, then opens its files (udisks may refuse outside a desktop
# session; the page explains that). Everything is torn down afterwards.
if [[ ${DS_SHOTS_VHBA:-0} == 1 && -w /dev/vhba_ctl ]]; then
    rt="$work/rt"; mkdir -m 700 "$rt"
    vd() { env XDG_RUNTIME_DIR="$rt" XDG_STATE_HOME="$work/demo/state" "$@"; }
    vdstop() {
        vd "$tgt/debug/drivesalvage-ui" vdrive daemon --stop >/dev/null 2>&1 || true
        sleep 2
        pkill -f "^$tgt/debug/drivesalvage-ui vdrive daemon" 2>/dev/null || true
        awk -v w="$work" '$2 ~ "^"w {print $2}' /proc/mounts | while read -r m; do
            fusermount3 -u -z "$m" 2>/dev/null || true
        done
    }
    trap 'vdstop; kill ${weston_pid:-0} 2>/dev/null || true; rm -rf "$work"' EXIT
    sock_dir=$XDG_RUNTIME_DIR
    run_vd() { local n=$1 p=$2; shift 2
        shot "$n" "$p" XDG_RUNTIME_DIR="$rt" WAYLAND_DISPLAY="$sock_dir/$socket" \
            XDG_STATE_HOME="$work/demo/state" DRIVESALVAGE_UI_VDRIVE_VENDOR=DSTEST "$@"; }
    run_vd 14-vdrives-real vdrives DRIVESALVAGE_UI_VDRIVE_IMAGE="$work/demo/holiday.iso" \
        DRIVESALVAGE_UI_ACTIONS=1500:win.start DRIVESALVAGE_UI_SHOT_DELAY=9000
    run_vd 15-vdrives-files vdrives DRIVESALVAGE_UI_VDRIVE_IMAGE="$work/demo/holiday.iso" \
        DRIVESALVAGE_UI_VDRIVE_DATA_MS=1500 DRIVESALVAGE_UI_SHOT_DELAY=9000
    grep -l DSTEST /sys/class/scsi_device/*/device/vendor 2>/dev/null | sed 's/^/vhba drive: /' || true
    # An authored audio CD (scripts/audio-oracle/gen.py) in a second DSTEST
    # drive: the Audio CD page reads it, rips it, and Diagnose asks it.
    dstest_srs() {
        for v in /sys/class/scsi_device/*/device/vendor; do
            grep -q DSTEST "$v" || continue
            ls "$(dirname "$v")/block" 2>/dev/null
        done | sort
    }
    before=$(dstest_srs)
    mkdir -p "$work/audio" "$work/rips"
    python3 "$(dirname "$0")/audio-oracle/gen.py" "$work/audio" >/dev/null
    run_vd 19-vdrives-audio vdrives DRIVESALVAGE_UI_VDRIVE_IMAGE="$work/audio/plain.cue" \
        DRIVESALVAGE_UI_ACTIONS=1500:win.start DRIVESALVAGE_UI_SHOT_DELAY=8000
    audio_sr=$(comm -13 <(echo "$before") <(dstest_srs) | head -1)
    if [[ -n $audio_sr ]]; then
        echo "audio drive: /dev/$audio_sr"
        run_vd 20-audio-info audio DRIVESALVAGE_UI_AUDIO_DEVICE="/dev/$audio_sr" \
            DRIVESALVAGE_UI_AUDIO_DIR="$work/rips" DRIVESALVAGE_UI_SHOT_DELAY=6000
        run_vd 21-audio-rip audio DRIVESALVAGE_UI_AUDIO_DEVICE="/dev/$audio_sr" \
            DRIVESALVAGE_UI_AUDIO_DIR="$work/rips" DRIVESALVAGE_UI_ACTIONS=5000:win.start \
            DRIVESALVAGE_UI_SHOT_DELAY=120000
        ls -R "$work/rips" | head -20
        run_vd 22-diagnose-optical diagnose DRIVESALVAGE_UI_DIAGNOSE_DEVICE="/dev/$audio_sr" \
            DRIVESALVAGE_UI_SHOT_DELAY=5000
    else
        echo "no audio drive appeared"
    fi
    vdstop
    # The Burn page on DSTEST virtual recorders (dry run, a confirmed burn,
    # Cancel) and a two-session CD-R on Disc backup: screenshots 26 to 29.
    # Needs the recorder from the CLI binary next to the app.
    if [[ -x $tgt/debug/drivesalvage ]]; then
        "$(dirname "$0")/vtest/ui-burntest.sh" "$tgt" "$work/burntest" "$out" || echo "ui-burntest failed"
    else
        echo "no $tgt/debug/drivesalvage: burn screenshots skipped"
    fi
    if grep -qs DSTEST /sys/class/scsi_device/*/device/vendor; then
        echo "DSTEST drives still present"
    else
        echo "vhba drives removed"
    fi
fi
# Tape capture (docs/DV-CAPTURE.md): this machine's own FireWire bus (only
# listed; no card on a test machine), a saved `dv list` of a camera this
# account may not open, then the simulated camcorder (DRIVESALVAGE_UI_DV_SIM):
# found, a long tape being captured, a damaged tape captured, recovered, and
# its MP4 copies (when ffmpeg is installed).
tapes="$work/tapes"
cat >"$work/dv-list-denied.json" <<'JSON'
{"tool":"drivesalvage","command":"dv list","nodes":[
 {"path":"/dev/fw0","owner_uid":0,"group":"root","mode":"0600","is_local":true,"open_error":null},
 {"path":"/dev/fw1","owner_uid":0,"group":"root","mode":"0600","sysfs_vendor":"Panasonic",
  "sysfs_model":"NV-GS180","is_local":false,"open_error":"Permission denied (os error 13)"}],
 "cameras":[],"hints":["/dev/fw1: Permission denied (os error 13) (owner uid 0, group root, mode 0600)"],
 "udev_rule":"SUBSYSTEM==\"firewire\", ATTR{units}==\"*0x00a02d:0x01*\", GROUP=\"video\", MODE=\"0660\""}
JSON
tape_shot() { local n=$1; shift; shot "$n" tape DRIVESALVAGE_UI_TAPE_DIR="$tapes" "$@"; }
tape_shot 30-tape-1-no-card
tape_shot 30-tape-2-permission DRIVESALVAGE_UI_DV_LIST="$work/dv-list-denied.json"
tape_shot 30-tape-3-camera DRIVESALVAGE_UI_DV_SIM=damaged:4
tape_shot 30-tape-4-capturing DRIVESALVAGE_UI_DV_SIM=demo:900 DRIVESALVAGE_UI_TAPE_DIR="$work/tapes-long" \
    DRIVESALVAGE_UI_TAPE_RUN=capture DRIVESALVAGE_UI_SHOT_DELAY=8000
tape_shot 30-tape-5-captured DRIVESALVAGE_UI_DV_SIM=damaged:4 DRIVESALVAGE_UI_TAPE_RUN=capture \
    DRIVESALVAGE_UI_SHOT_DELAY=15000
tape_shot 30-tape-6-recovered DRIVESALVAGE_UI_DV_SIM=damaged:4 DRIVESALVAGE_UI_TAPE_PROJECT="$tapes/tape01" \
    DRIVESALVAGE_UI_TAPE_RUN=recover DRIVESALVAGE_UI_SHOT_DELAY=15000
if command -v ffmpeg >/dev/null; then
    tape_shot 30-tape-7-mp4 DRIVESALVAGE_UI_DV_SIM=damaged:4 DRIVESALVAGE_UI_TAPE_PROJECT="$tapes/tape01" \
        DRIVESALVAGE_UI_TAPE_RUN=convert DRIVESALVAGE_UI_SHOT_DELAY=30000
    ls "$tapes/tape01/mp4" 2>/dev/null | sed 's/^/tape mp4: /' || true
fi
grep -q '"label":"holiday"' "$work/demo/state/drivesalvage/jobs.jsonl" \
    && echo "ui rescue job logged" || echo "ui rescue job NOT logged"
cat "$work/demo.txt"
grep -v '^screenshot:' "$work/app.log" | tail -20 || true
ls -l "$out"
