#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Screenshots of the desktop app drivesalvage-gui with its own harness
# (`drivesalvage-gui --screenshot`, docs/GUI.md "Screenshot harness"): every
# named state with demo data, rendered by Slint's software renderer at
# 1280x800 and 420x800, scale 1 and 2. No window, no display, no device: the
# only files written are the PNGs.
#
# Usage: scripts/ui-screenshots.sh TARGET_DIR|BINARY OUT_DIR [NAME]
#   TARGET_DIR  a cargo target dir holding release/ or debug/drivesalvage-gui
#               (release preferred), or the binary itself (/usr/bin/...)
#   OUT_DIR     a new or empty folder for NAME-WxH@Sx.png
#   NAME        only the states whose name contains NAME (e.g. backup-)
# The deprecated GTK app's screenshots: scripts/ui-screenshots-gtk.sh.
set -euo pipefail
src=${1:?usage: ui-screenshots.sh TARGET_DIR|BINARY OUT_DIR [NAME]}
out=${2:?usage: ui-screenshots.sh TARGET_DIR|BINARY OUT_DIR [NAME]}
only=${3:-}
if [[ -f $src && -x $src ]]; then
    app=$src
elif [[ -x $src/release/drivesalvage-gui ]]; then
    app=$src/release/drivesalvage-gui
elif [[ -x $src/debug/drivesalvage-gui ]]; then
    app=$src/debug/drivesalvage-gui
else
    echo "ui-screenshots.sh: no drivesalvage-gui in $src" >&2
    exit 1
fi
if [[ -e $out && -n $(ls -A "$out") ]]; then
    echo "ui-screenshots.sh: $out is not empty" >&2
    exit 1
fi
mkdir -p "$out"
"$app" --version
# No display is needed or used: keep the app off the desktop's session.
args=(--screenshot "$out")
[[ -n $only ]] && args+=(--only "$only")
env -u DISPLAY -u WAYLAND_DISPLAY "$app" "${args[@]}" >/dev/null
n=$(find "$out" -name '*.png' | wc -l)
if (( n == 0 )); then
    echo "ui-screenshots.sh: no screenshots written" >&2
    exit 1
fi
echo "ui-screenshots.sh: $n screenshots in $out"
