#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Generate THIRD-PARTY-LICENSES.md (the crates linked into the shipped
# binaries, with their licence texts) from Cargo.lock with cargo-about.
#
# usage: scripts/third-party.sh [--check] [OUTPUT]
#   --check  fail if the committed THIRD-PARTY-LICENSES.md is out of date
#   OUTPUT   where to write (default: THIRD-PARTY-LICENSES.md)
#
# Needs: cargo install --locked cargo-about --features cli
# Run it after every dependency change and commit the result.
set -euo pipefail
cd "$(dirname "$0")/.."

check=0
out=THIRD-PARTY-LICENSES.md
for a in "$@"; do
  case "$a" in
    --check) check=1 ;;
    -h|--help) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "third-party.sh: unknown argument '$a'" >&2; exit 2 ;;
    *) out=$a ;;
  esac
done

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
cargo about generate --frozen --workspace --fail \
  -c packaging/about/about.toml packaging/about/about.hbs -o "$tmp"
# The template's own SPDX comment is a Handlebars comment; drop trailing blanks.
sed -i -e 's/[[:space:]]*$//' "$tmp"
sed -i -e ':a' -e '/^\n*$/{$d;N;ba' -e '}' "$tmp"

if (( check )); then
  if ! cmp -s "$tmp" "$out"; then
    echo "third-party.sh: $out is out of date; run scripts/third-party.sh and commit it" >&2
    diff -u "$out" "$tmp" | head -40 >&2 || true
    exit 1
  fi
  echo "third-party.sh: $out is up to date"
else
  cp "$tmp" "$out"
  echo "third-party.sh: wrote $out"
fi
