#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Summary of skipped tests from a `cargo test -- --show-output` log
# (scripts/check.sh). Some tests pass without checking anything when an
# oracle tool, a fixture variable or a live virtual drive is missing; they
# print a line with "skipped" or "skipping" (docs/TESTING.md). This prints how
# many did, and which, plus the #[ignore] count. It never fails the gate.
# usage: scripts/test-skips.sh LOG
set -euo pipefail
log=${1:?usage: scripts/test-skips.sh LOG}

awk '
  # "     Running tests/x.rs (target/debug/deps/x-0123abcd)" names the binary.
  /^ *Running / {
    bin = $NF; gsub(/[()]/, "", bin); sub(/.*\//, "", bin); sub(/-[0-9a-f]+$/, "", bin)
    next
  }
  /^ *Doc-tests / { bin = $2; next }
  /^---- .* stdout ----$/ { cur = bin " " $2; next }
  /^(successes|failures):$/ || /^test result:/ { cur = "" }
  /^test result:/ {
    for (i = 1; i < NF; i++) {
      if ($(i + 1) ~ /^passed/) passed += $i
      if ($(i + 1) ~ /^ignored/) ignored += $i
    }
  }
  cur != "" && tolower($0) ~ /skipp(ed|ing)/ {
    if (!(cur in seen)) { seen[cur] = $0; order[n++] = cur }
  }
  END {
    printf "test-skips: %d passed, %d ignored (#[ignore]: run with --ignored)\n", passed, ignored
    printf "test-skips: %d passing tests skipped some or all of their checks (a tool, fixture or live drive is missing; docs/TESTING.md)\n", n
    for (i = 0; i < n; i++) printf "  %s: %s\n", order[i], seen[order[i]]
    if (ENVIRON["GITHUB_ACTIONS"] == "true" && n > 0)
      printf "::notice title=Skipped tests::%d passing tests skipped some or all of their checks (docs/TESTING.md)\n", n
  }
' "$log"
