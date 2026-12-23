#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Screenshots of every page of the deprecated GTK app drivesalvage-ui (the
# packaged app is drivesalvage-gui: scripts/ui-screenshots.sh) on a private
# headless Weston
# (never the user's display), with demo data from
# crates/appcore/examples/demo_data.rs (cargo build -p drivesalvage-appcore
# --examples).
# Usage: scripts/ui-screenshots-gtk.sh TARGET_DIR OUT_DIR [WIDTHxHEIGHT]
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
# Files: a made-up memory card (MBR + FAT16, a photo with an unreadable
# sector, deleted files); the photo folder open, one photo previewed, then
# with deleted files shown.
card=$(sed -n 's/^disk-image: //p' "$work/demo.txt")
shot 26-files files DRIVESALVAGE_UI_FILES_IMAGE="$card" DRIVESALVAGE_UI_FILES_EXPAND=/DCIM,/DCIM/100CANON \
    DRIVESALVAGE_UI_FILES_SELECT=/DCIM/100CANON/IMG_0002.JPG DRIVESALVAGE_UI_SHOT_DELAY=5000
shot 27-files-deleted files DRIVESALVAGE_UI_FILES_IMAGE="$card" DRIVESALVAGE_UI_FILES_DELETED=1 \
    DRIVESALVAGE_UI_FILES_EXPAND=/DCIM,/DCIM/100CANON,/Documents DRIVESALVAGE_UI_SHOT_DELAY=5000
shot 31-library-new library
# Library check (docs/ARCHIVE.md): a made-up library of three discs, one
# picture changed after it was archived; the dialog runs the check.
"$tgt/debug/examples/demo_library" "$work/check-library" >/dev/null
shot 36-library-check library DRIVESALVAGE_UI_LIBRARY="$work/check-library" \
    DRIVESALVAGE_UI_LIBRARY_CHECK=run DRIVESALVAGE_UI_SHOT_DELAY=5000
# Settings, Alerts group (docs/ALERTS.md): ntfy switched on and opened.
mkdir -p "$work/alerts"
printf '{"ntfy": {"enabled": true, "server": "https://ntfy.sh", "topic": "my-disc-archive"}}\n' \
    >"$work/alerts/alerts.json"
shot 37-settings-alerts settings DRIVESALVAGE_UI_ALERTS_DIR="$work/alerts" DRIVESALVAGE_UI_ALERTS_EXPAND=ntfy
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
    # Disc library (docs/ARCHIVE.md): two discs archived with the CLI into a
    # new library, then the page reading a large DVD mid-batch, waiting for
    # the next disc, searching the catalogue and a disc's details: 32 to 35.
    if [[ -x $tgt/debug/drivesalvage ]]; then
        lib="$work/library"; ds="$tgt/debug/drivesalvage"
        mkdir -p "$work/family/DCIM" "$work/big"
        if command -v magick >/dev/null; then
            for i in 1 2 3 4 5 6; do
                magick -seed $i -size 320x240 plasma: "$work/family/DCIM/IMG_00$i.JPG" 2>/dev/null || true
            done
            touch -d '2024-06-21 12:00' "$work/family/DCIM"/*
        fi
        printf 'Family photos\n' >"$work/family/README.TXT"
        head -c 400M /dev/urandom >"$work/big/BACKUP.BIN"
        xorriso -as mkisofs -quiet -R -J -V FAMILY_2024 -o "$work/family.iso" "$work/family" 2>/dev/null
        xorriso -as mkisofs -quiet -R -J -V OFFICE_BACKUP -o "$work/big.iso" "$work/big" 2>/dev/null
        lsr=$(vd "$ds" vdrive mount "$work/demo/holiday.iso" --media cdr --vendor DSTEST --json |
            python3 -c 'import json,sys; r=json.load(sys.stdin)["result"]; print(r["block"], r["drive"])' || true)
        lnum=${lsr#* }; lsr=${lsr% *}
        if [[ $lsr == /dev/sr* && $(tr -d ' ' <"/sys/class/block/${lsr#/dev/}/device/vendor") == DSTEST ]]; then
            echo "library drive: $lsr"
            vd "$ds" archive run --drive "$lsr" --library "$lib" --max-discs 1 --wait 60 >/dev/null 2>&1 || true
            vd "$ds" vdrive load "$lnum" "$work/family.iso" --media dvd >/dev/null 2>&1 || true
            vd "$ds" archive run --drive "$lsr" --library "$lib" --max-discs 1 --wait 60 >/dev/null 2>&1 || true
            vd "$ds" vdrive load "$lnum" "$work/big.iso" --media dvd >/dev/null 2>&1 || true
            lib_shot() { local n=$1; shift
                run_vd "$n" library DRIVESALVAGE_UI_LIBRARY="$lib" DRIVESALVAGE_UI_LIBRARY_DRIVE="$lsr" "$@"; }
            lib_shot 32-library-batch DRIVESALVAGE_UI_ACTIONS=1500:win.start DRIVESALVAGE_UI_SHOT_DELAY=9000
            eject "$lsr" 2>/dev/null || true
            lib_shot 33-library-insert DRIVESALVAGE_UI_ACTIONS=1500:win.start DRIVESALVAGE_UI_SHOT_DELAY=6000
            lib_shot 34-library-catalogue DRIVESALVAGE_UI_LIBRARY_SEARCH=2024 DRIVESALVAGE_UI_SHOT_DELAY=4000
            fam=$(vd "$ds" archive search "$lib" FAMILY_2024 --json |
                python3 -c 'import json,sys; print(json.load(sys.stdin)["result"][0]["id"])' || true)
            lib_shot 35-library-disc DRIVESALVAGE_UI_LIBRARY_OPEN="$fam" DRIVESALVAGE_UI_SHOT_DELAY=4000
            # Three DSTEST drives at once (36), then a three-drive batch's
            # report (37): a new disc, a duplicate and a DVD reporting CSS
            # (refused with --protection skip).
            dsr() { vd "$ds" vdrive mount "$@" --vendor DSTEST --json |
                python3 -c 'import json,sys; r=json.load(sys.stdin)["result"]; print(r["block"], r["drive"])' || true; }
            head -c 200M /dev/urandom >"$work/big/BACKUP.BIN"
            xorriso -as mkisofs -quiet -R -J -V TAX_PAPERS -o "$work/big2.iso" "$work/big" 2>/dev/null
            mkdir -p "$work/film/VIDEO_TS" && head -c 4M /dev/urandom >"$work/film/VIDEO_TS/VTS_01_1.VOB"
            xorriso -as mkisofs -quiet -R -J -V FILM -o "$work/film.iso" "$work/film" 2>/dev/null
            s2=$(dsr "$work/big2.iso" --media dvd); n2=${s2#* }; s2=${s2% *}
            s3=$(dsr "$work/family.iso" --media dvd); n3=${s3#* }; s3=${s3% *}
            if [[ $s2 == /dev/sr* && $s3 == /dev/sr* &&
                $(tr -d ' ' <"/sys/class/block/${s2#/dev/}/device/vendor") == DSTEST &&
                $(tr -d ' ' <"/sys/class/block/${s3#/dev/}/device/vendor") == DSTEST ]]; then
                echo "library drives: $lsr $s2 $s3"
                vd "$ds" vdrive load "$lnum" "$work/big.iso" --media dvd >/dev/null 2>&1 || true
                lib_shot 36-library-drives DRIVESALVAGE_UI_LIBRARY_DRIVES="$lsr,$s2,$s3" \
                    DRIVESALVAGE_UI_LIBRARY_ALL=1 DRIVESALVAGE_UI_ACTIONS=1500:win.start \
                    DRIVESALVAGE_UI_SHOT_DELAY=9000
                for d in "$lsr" "$s2" "$s3"; do eject "$d" 2>/dev/null || true; done
                mkdir -p "$work/garden/DCIM"
                cp "$work/family/DCIM"/IMG_001.JPG "$work/garden/DCIM/GARDEN.JPG" 2>/dev/null || true
                printf 'Garden\n' >"$work/garden/README.TXT"
                xorriso -as mkisofs -quiet -R -J -V GARDEN_2025 -o "$work/garden.iso" "$work/garden" 2>/dev/null
                vd "$ds" vdrive load "$lnum" "$work/garden.iso" --media cdr >/dev/null 2>&1 || true
                vd "$ds" vdrive load "$n2" "$work/film.iso" --media dvd --dvd-copyright css >/dev/null 2>&1 || true
                vd "$ds" vdrive load "$n3" "$work/family.iso" --media dvd >/dev/null 2>&1 || true
                sleep 2
                vd "$ds" archive run --drive "$lsr" --drive "$s2" --drive "$s3" --library "$lib" \
                    --protection skip --name "Shoebox 2" --wait 8 >/dev/null 2>&1 || true
                lib_shot 37-library-report DRIVESALVAGE_UI_LIBRARY_REPORT=latest DRIVESALVAGE_UI_SHOT_DELAY=4000
            else
                echo "no second and third library drive: screenshots 36 and 37 skipped"
            fi
            vd "$ds" archive list "$lib" || true
        else
            echo "no library drive: library screenshots skipped"
        fi
        vd "$ds" vdrive unmount --all --force >/dev/null 2>&1 || true
        vdstop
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
