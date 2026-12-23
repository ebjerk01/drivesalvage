#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Toolkit guard: drivesalvage-appcore (crates/appcore) is the toolkit-free
# core of the desktop app (crates/gui). Its dependency tree (normal, build
# and dev dependencies, all features) must not contain GTK, GDK, glib, gio,
# libadwaita or their -sys/-macros crates, nor Slint.
set -euo pipefail
cd "$(dirname "$0")/.."

tree=$(cargo tree -p drivesalvage-appcore --all-features --edges normal,build,dev \
  --prefix none --format '{p}')
bad=$(grep -E '^(gtk|gtk4|gdk|gdk4|gdk-pixbuf|gsk4|glib|gio|gobject|libadwaita|pango|cairo|graphene|slint|i-slint)([-_][a-z0-9_-]+)? v' \
  <<<"$tree" | sort -u || true)
if [[ -n "$bad" ]]; then
  echo "appcore guard: drivesalvage-appcore depends on a GUI toolkit:"
  echo "$bad"
  echo "  move the toolkit code into the front end (crates/gui) behind a trait"
  exit 1
fi
echo "appcore guard: $(sed "s| (\*)$||" <<<"$tree" | sort -u | wc -l) crates, no GUI toolkit"
