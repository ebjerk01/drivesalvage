#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Provenance guard (docs/PROVENANCE.md): every non-test source file under
# crates/*/src, and every build script, must carry a provenance note in a
# comment ("//! Provenance: ..." or a "//! # Provenance" section) saying what
# it was written from. Test modules (tests.rs, *_tests.rs) and tests/ are
# exempt. Outside a git checkout (a synced copy on a build host) uses find.
set -euo pipefail
cd "$(dirname "$0")/.."

list_sources() {
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git ls-files -z -- 'crates/*/src/*.rs' 'crates/*/build.rs'
  else
    find crates \( -path 'crates/*/src/*.rs' -o -path 'crates/*/build.rs' \) \
      -type f -print0
  fi
}

missing=0
checked=0
while IFS= read -r -d '' f; do
  case "${f##*/}" in
    tests.rs | *_tests.rs) continue ;;
  esac
  checked=$((checked + 1))
  if ! grep -q -E '^[[:space:]]*//[!/].*Provenance' "$f"; then
    echo "provenance guard: no 'Provenance' note in $f"
    missing=$((missing + 1))
  fi
done < <(list_sources)

if ((missing > 0)); then
  echo "provenance guard: $missing of $checked files lack a provenance note;"
  echo "  add '//! Provenance: ...' to the module docs (see docs/PROVENANCE.md)."
  exit 1
fi
echo "provenance guard: $checked files ok"
